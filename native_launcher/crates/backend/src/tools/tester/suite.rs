//! The Tester suite's MCP tools (`backend/tools/tester/suite.py`, `@plugin_mcp_tool("uefn")`):
//! the device graph (live or a given snapshot), the offline simulator and audit, the Verse
//! harness, editor-log results and the session / actor-state probes.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use super::device_sim::{device_graph_audit as audit, simulate_device_event as simulate};
use super::harness::{self, Case};
use super::live::{list_tester_devices, snapshot_live};
use super::session::start_game;
use crate::bridge::listener::{listener, REQUEST_TIMEOUT_S};
use crate::files::writer::Op;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::edit::Writing;
use crate::tools::core::{answer, arg_bool, arg_int, arg_str, tool_json, Access};
use crate::tools::Run;

type Out = Result<String, String>;

const NO_ROOT: &str = "No UEFN project root configured";
const SIM_EVENT: &str = "InteractedWithEvent";

/// `_project_root`: the open project, by the rules file tools use.
/// ponytail: Python reads Settings' `uefn_project_root` through the Verse LSP normaliser;
/// the file tools' root is that same project.
async fn project_root(who: &Value) -> String {
    Access::of(who).await.map(|a| a.writer.root.to_string_lossy().into_owned()).unwrap_or_default()
}

async fn send(who: &Value, command: &str, params: Value) -> Result<Value, String> {
    listener().send_as(who, command, &params, REQUEST_TIMEOUT_S).await.map_err(|e| e.message().to_string())
}

fn pretty(args: &Value) -> bool {
    arg_bool(args, "pretty")
}

fn reply(value: &Value, args: &Value) -> Out {
    Ok(tool_json(value, pretty(args)))
}

/// An int argument, `default` when it was not sent.
fn int_or(args: &Value, name: &str, default: i64) -> Result<i64, String> {
    if args.get(name).is_none_or(Value::is_null) { Ok(default) } else { arg_int(args, name) }
}

fn float_or(args: &Value, name: &str, default: f64) -> f64 {
    args.get(name).and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))).unwrap_or(default)
}

/// A string argument with a default when it was not sent (an empty one stays empty).
fn str_or(args: &Value, name: &str, default: &str) -> String {
    args.get(name).filter(|v| !v.is_null()).map(pystr).unwrap_or_else(|| default.to_string())
}

fn list(args: &Value, name: &str) -> Vec<Value> {
    args[name].as_array().cloned().unwrap_or_default()
}

fn parse(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| e.to_string())
}

/// `_snapshot_live`: the live graph, or the reason there is none.
async fn live(who: &Value, kwargs: Map<String, Value>) -> Result<Value, String> {
    let (snap, _, err) = snapshot_live(who, &kwargs).await;
    snap.ok_or_else(|| err.filter(|e| !e.is_empty()).unwrap_or_else(|| "UEFN offline — no live device graph".into()))
}

fn limit_only(limit: i64) -> Map<String, Value> {
    Map::from_iter([("limit".to_string(), json!(limit))])
}

/// The given `snapshot_json`, else the live graph.
async fn snapshot(args: &Value, who: &Value) -> Result<Value, String> {
    let given = arg_str(args, "snapshot_json");
    if given.trim().is_empty() { live(who, limit_only(100)).await } else { parse(&given) }
}

async fn device_graph_snapshot(args: Value, who: Value) -> Out {
    let mut kwargs = Map::new();
    kwargs.insert("label_filter".into(), json!(arg_str(&args, "label_filter")));
    kwargs.insert("class_filter".into(), json!(arg_str(&args, "class_filter")));
    kwargs.insert("limit".into(), json!(int_or(&args, "limit", 100)?));
    for flag in ["include_editables", "include_events"] {
        kwargs.insert(flag.into(), json!(args.get(flag).is_none_or(Value::is_null) || arg_bool(&args, flag)));
    }
    reply(&live(&who, kwargs).await?, &args)
}

async fn simulate_device_event(args: Value, who: Value) -> Out {
    let snap = snapshot(&args, &who).await?;
    reply(&simulate(&snap, &arg_str(&args, "device"), &str_or(&args, "event", SIM_EVENT), 12), &args)
}

async fn device_graph_audit(args: Value, who: Value) -> Out {
    reply(&audit(&snapshot(&args, &who).await?), &args)
}

#[allow(clippy::disallowed_methods)]
async fn verse_test_scaffold(args: Value, who: Value) -> Out {
    let rel = harness::HARNESS_REL;
    let writing = Writing::of(&who).await?;
    let exists = writing.writer.root.join(rel).is_file();
    if exists && !arg_bool(&args, "overwrite") {
        return reply(&json!({"ok": true, "path": rel, "created": false, "note": "already exists — pass overwrite=true to replace"}), &args);
    }
    let content = harness::SCAFFOLD_TEMPLATE.to_string();
    let op = if exists { Op::Write { content, expected_hash: None } } else { Op::Create { content } };
    let result = writing.write(rel, op, "verse_test_scaffold").await?;
    let mut payload = json!({"ok": true, "path": result.path, "created": true, "bytes": result.bytes_written});
    let extra = result.to_payload();
    for key in ["changeset", "in_lane", "warning"] {
        if let Some(value) = extra.get(key) {
            payload[key] = value.clone();
        }
    }
    reply(&payload, &args)
}

/// Another tool's text answer; its error result as Err.
async fn call(name: &str, args: Value, who: &Value) -> Out {
    let called = crate::tools::run(name, &args, who).ok_or_else(|| format!("{name} is not a Rust tool"))?;
    let out = called.await;
    let body = pystr(&out["content"][0]["text"]);
    if out["isError"] == true {
        let prefix = format!("Error executing tool {name}: ");
        return Err(body.strip_prefix(&prefix).unwrap_or(&body).to_string());
    }
    Ok(body)
}

async fn verse_test_run(args: Value, who: Value) -> Out {
    let compile_raw = call("workspace_compile_verse", json!({"pretty": false}), &who).await?;
    let compile = parse(&compile_raw).unwrap_or_else(|_| json!({"raw": compile_raw}));
    let push = match call("workspace_push_verse_changes", json!({"pretty": false}), &who).await.and_then(|raw| parse(&raw)) {
        Ok(push) => push,
        Err(exc) => json!({"ok": false, "error": exc}),
    };
    let session = if arg_bool(&args, "start_session") {
        let mut session = start_game(&who).await;
        session["started"] = json!(truthy(&session["ok"]));
        session
    } else {
        json!({"started": false})
    };
    reply(&json!({"compile": compile, "push": push, "session": session}), &args)
}

async fn verse_test_results(args: Value, who: Value) -> Out {
    let params = json!({"last_n": int_or(&args, "last_n", 500)?, "since_offset": int_or(&args, "since_offset", 0)?, "regex": r"\[DUCKY-TEST\]"});
    let log = send(&who, "get_editor_log", params).await?;
    let lines: Vec<String> = log["lines"].as_array().into_iter().flatten().map(pystr).collect();
    let mut parsed = harness::parse_test_results(&lines);
    parsed["log_offset"] = log.get("offset").cloned().unwrap_or(Value::Null);
    parsed["log_file"] = log.get("file").cloned().unwrap_or(Value::Null);
    if truthy(&log["error"]) {
        parsed["log_error"] = log["error"].clone();
    }
    reply(&parsed, &args)
}

async fn actor_state_snapshot(args: Value, who: Value) -> Out {
    let params = json!({
        "labels": list(&args, "labels"), "label_filter": arg_str(&args, "label_filter"), "limit": int_or(&args, "limit", 50)?,
        "scope": str_or(&args, "scope", "devices"), "fields": list(&args, "fields"),
    });
    reply(&send(&who, "actor_state_snapshot", params).await?, &args)
}

async fn actor_state_diff(args: Value, who: Value) -> Out {
    let (before, after) = (parse(&arg_str(&args, "before_json"))?, parse(&arg_str(&args, "after_json"))?);
    let params = json!({
        "before": before, "after": after, "epsilon": float_or(&args, "epsilon", 1.0),
        "rotation_epsilon": float_or(&args, "rotation_epsilon", 0.5), "scale_epsilon": float_or(&args, "scale_epsilon", 0.01),
    });
    reply(&send(&who, "actor_state_diff", params).await?, &args)
}

async fn tester_list_devices(args: Value, who: Value) -> Out {
    let root = project_root(&who).await;
    reply(&list_tester_devices(&who, &root, &Map::new()).await, &args)
}

async fn tester_list_tests(args: Value, who: Value) -> Out {
    let root = project_root(&who).await;
    if root.is_empty() {
        return reply(&json!({"ok": false, "error": NO_ROOT, "tests": []}), &args);
    }
    let tests = harness::list_harness_tests(&root);
    let count = tests.len();
    reply(&json!({"ok": true, "tests": tests, "count": count}), &args)
}

async fn tester_create_simulation(args: Value, who: Value) -> Out {
    let root = project_root(&who).await;
    if root.is_empty() {
        return reply(&json!({"ok": false, "error": NO_ROOT}), &args);
    }
    let (name, device) = (arg_str(&args, "name"), arg_str(&args, "device"));
    if name.trim().is_empty() || device.trim().is_empty() {
        return reply(&json!({"ok": false, "error": "name and device are required"}), &args);
    }
    let event = Some(str_or(&args, "event", SIM_EVENT)).filter(|e| !e.is_empty()).unwrap_or_else(|| SIM_EVENT.into());
    reply(&harness::save_simulation_scenario(&root, name.trim(), device.trim(), &event, &list(&args, "expect_effects"))?, &args)
}

async fn tester_run_simulation(args: Value, who: Value) -> Out {
    let root = project_root(&who).await;
    let (name, device) = (arg_str(&args, "name"), arg_str(&args, "device"));
    let event = str_or(&args, "event", SIM_EVENT);
    let scenario = if !name.trim().is_empty() {
        if root.is_empty() {
            return reply(&json!({"ok": false, "error": NO_ROOT}), &args);
        }
        let loaded = harness::load_simulation_scenario(&root, name.trim())?;
        if !truthy(&loaded["ok"]) {
            return reply(&loaded, &args);
        }
        let mut scenario = loaded["scenario"].as_object().cloned().unwrap_or_default();
        scenario.insert("_path".into(), loaded["path"].clone());
        scenario
    } else {
        if device.trim().is_empty() {
            return reply(&json!({"ok": false, "error": "pass name= (saved scenario) or device="}), &args);
        }
        let event = if event.is_empty() { SIM_EVENT.to_string() } else { event.clone() };
        json!({"name": device, "device": device, "event": event, "expect_effects": list(&args, "expect_effects")}).as_object().cloned().unwrap_or_default()
    };
    let snap = if arg_str(&args, "snapshot_json").trim().is_empty() {
        match live(&who, limit_only(100)).await {
            Ok(snap) => snap,
            Err(exc) => return reply(&json!({"ok": false, "error": format!("snapshot failed: {exc}")}), &args),
        }
    } else {
        parse(&arg_str(&args, "snapshot_json"))?
    };
    let pick = |key: &str| scenario.get(key).filter(|v| truthy(v)).map(pystr);
    let sim_device = pick("device").unwrap_or_else(|| device.clone());
    let sim_event = pick("event").or_else(|| Some(event.clone()).filter(|e| !e.is_empty())).unwrap_or_else(|| SIM_EVENT.into());
    let sim = simulate(&snap, &sim_device, &sim_event, 12);
    let expected = scenario.get("expect_effects").filter(|v| truthy(v)).and_then(Value::as_array).cloned().unwrap_or_else(|| list(&args, "expect_effects"));
    let comparison = if expected.is_empty() {
        let got: std::collections::BTreeSet<String> = sim["effects"].as_array().into_iter().flatten().map(|e| if truthy(&e["kind"]) { pystr(&e["kind"]) } else { String::new() }).collect();
        json!({"ok": truthy(&sim["ok"]), "expected": [], "got": got, "missing": [], "note": "no expect_effects — reporting trace only"})
    } else {
        harness::compare_simulation_effects(&sim, &expected)
    };
    let ok = truthy(&comparison["ok"]);
    let get = |key: &str| scenario.get(key).cloned().unwrap_or(Value::Null);
    let summary = json!({"name": get("name"), "device": get("device"), "event": get("event"), "path": get("_path")});
    reply(&json!({"ok": ok, "scenario": summary, "simulation": sim, "comparison": comparison, "status": if ok { "PASS" } else { "FAIL" }}), &args)
}

async fn verse_test_add_case(args: Value, who: Value) -> Out {
    let root = project_root(&who).await;
    if root.is_empty() {
        return reply(&json!({"ok": false, "error": NO_ROOT}), &args);
    }
    let name = arg_str(&args, "name");
    if name.trim().is_empty() {
        return reply(&json!({"ok": false, "error": "name is required"}), &args);
    }
    let text = |key: &str| arg_str(&args, key);
    let (actual, expected, condition, lo, hi, setup_line) = (text("actual"), text("expected"), text("condition"), text("lo"), text("hi"), text("setup_line"));
    let case = Case { actual: &actual, expected: &expected, condition: &condition, lo: &lo, hi: &hi, setup_line: &setup_line };
    match harness::add_verse_test_case(&root, name.trim(), &str_or(&args, "kind", "equal"), &case) {
        Ok(result) => reply(&result, &args),
        // Python's ValueError is an answer; a failed write raises.
        Err(why) if why.starts_with("unknown expect kind") => reply(&json!({"ok": false, "error": why}), &args),
        Err(why) => Err(why),
    }
}

macro_rules! tools {
    ($($name:ident),* $(,)?) => {
        HashMap::from([$((stringify!($name), (|args, who| Box::pin(async move { answer(stringify!($name), $name(args, who).await) })) as Run)),*])
    };
}

/// The Tester suite's tools, in `tools::table()`'s shape. `tester_get_results` is
/// `verse_test_results` under its alias; `session_status` is `tools_uefn::simple`'s.
pub fn tools() -> HashMap<&'static str, Run> {
    let mut table = tools!(
        device_graph_snapshot, simulate_device_event, device_graph_audit, verse_test_scaffold, verse_test_run, verse_test_results,
        actor_state_snapshot, actor_state_diff, tester_list_devices, tester_list_tests, tester_create_simulation,
        tester_run_simulation, verse_test_add_case,
    );
    table.insert("tester_get_results", (|args, who| Box::pin(async move { answer("tester_get_results", verse_test_results(args, who).await) })) as Run);
    table
}
