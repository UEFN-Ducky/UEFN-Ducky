//! Panel UI tools that ask the windows through the question broker (`panel_ui.py`,
//! `panel_i18n.py`): `ducky_ui_navigate`, `ducky_ui_list_targets`, `ducky_ui_show`,
//! `ducky_walkthrough_run`, `ducky_ui_queue_file_pick` and the language pair.
//!
//! Two calls go to Python ([`runs_here`]):
//! - `ducky_ui_navigate` to a `plugin_panel`. Hand-off: plugins — the panels plugins register
//!   (`ui_registry.get_contributions()["ui_panels"]`).
//! - `ducky_ui_show` with a `box` (a desktop spotlight on another program's window).
//!   Hand-off: tools_window — every top-level window by title or hwnd, and the annotated
//!   capture saved for agents (`window_spotlight.prepare_window_show`); the overlay itself
//!   is drawn by the window process's Tk loop (`window_show` stays in `PYTHON_RPC`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::panel_rest::ui_rpc;
use crate::store::pyjson::truthy;
use crate::tools::core::{arg_bool, arg_str, text, tool_json};
use crate::tools::Run;

/// `panel_rpc`'s default budget; a Show me answers once it is on screen within it too.
const BUDGET: Duration = Duration::from_secs(30);
/// `wait=true`: until the person presses the popup's close button.
const SHOW_CLOSE: Duration = Duration::from_secs(900);
/// A walkthrough is paced by the person (Skip / Got it end it earlier).
const WALKTHROUGH: Duration = Duration::from_secs(300);
const MAX_SHOW_TARGETS: usize = 8;
const MAX_SHOW_STEPS: usize = 12;
const TARGET_KEYS: [&str; 6] = ["id", "role", "name", "text", "within", "nth"];
/// The window the person last used takes a Show me within this, else any window may.
const ACK: Duration = Duration::from_millis(2500);

/// Routes `ducky_ui_navigate` takes, as the window's navigate handler knows them.
const ROUTES: [&str; 27] = [
    "settings", "settings.store", "settings.general", "settings.llms", "settings.mcp", "settings.mcp_plugins",
    "settings.skills", "settings.appearance", "settings.audio", "settings.duckies", "settings.plans", "settings.memory",
    "settings.languages", "settings.log_errors", "settings.app_data", "settings.permissions", "settings.tab", "chat",
    "plugin_panel", "changes", "workflows", "skills_studio", "terminals", "plans", "project_picker", "files", "chats",
];

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("ducky_ui_navigate", (|args, _| Box::pin(ducky_ui_navigate(args))) as Run),
        ("ducky_ui_list_targets", |args, _| Box::pin(ducky_ui_list_targets(args))),
        ("ducky_ui_show", |args, _| Box::pin(ducky_ui_show(args))),
        ("ducky_walkthrough_run", |args, _| Box::pin(ducky_walkthrough_run(args))),
        ("ducky_ui_queue_file_pick", |args, _| Box::pin(ducky_ui_queue_file_pick(args))),
        ("ducky_i18n_list_languages", |args, _| Box::pin(ducky_i18n_list_languages(args))),
        ("ducky_i18n_set_language", |args, _| Box::pin(ducky_i18n_set_language(args))),
    ])
}

/// False for a plugin's panel (Python's plugin host knows them) and for a Show me on
/// another program's window (Python draws it).
pub fn runs_here(name: &str, args: &Value) -> bool {
    let boxed = |v: &Value| v.get("box").is_some_and(|b| !b.is_null());
    let on_window = boxed(args) || args["steps"].as_array().is_some_and(|steps| steps.iter().any(boxed));
    !(name == "ducky_ui_navigate" && arg_str(args, "route").trim() == "plugin_panel" || name == "ducky_ui_show" && on_window)
}

/// `panel_rpc`: one request to the windows, its result, or `{"error": "timeout"}` /
/// `{"error": "panel not open"}`. As `/__panel_rpc` does it: a Show me goes to the window
/// the person last used first.
pub async fn panel_rpc(api: &Api, method: &str, params: Map<String, Value>, budget: Duration) -> Value {
    let started = Instant::now();
    let window = ui_rpc::window_for(method).await;
    let mut sent = params.clone();
    if !window.is_empty() {
        sent.insert("_for_client".into(), window.clone().into());
    }
    let Ok((rid, event)) = ui_rpc::submit(api, method, &sent).await else { return json!({"error": "panel not open"}) };
    api.publish(vec![event.clone()]);
    if !window.is_empty() && !ui_rpc::wait_ack(&rid, ACK).await {
        // The window the person last used didn't take it (closed?): any window may.
        let mut anyone = event;
        anyone["params"] = Value::Object(params);
        api.publish(vec![anyone]);
    }
    let left = budget.saturating_sub(started.elapsed()).max(Duration::from_secs(1));
    match ui_rpc::wait(&rid, left).await {
        Some(Value::Object(result)) => Value::Object(result),
        Some(other) => json!({"result": other}),
        None => {
            ui_rpc::cancel(&rid).await;
            json!({"error": "timeout", "timed_out": true})
        }
    }
}

fn app() -> Result<&'static std::sync::Arc<Api>, Value> {
    crate::bridge::island_host::app().ok_or_else(|| json!({"error": "panel not open"}))
}

fn params(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

async fn ducky_ui_navigate(args: Value) -> Value {
    let route = arg_str(&args, "route").trim().to_string();
    let out = if ROUTES.contains(&route.as_str()) {
        json!({"ok": true, "route": route, "item_id": arg_str(&args, "item_id").trim(), "in_chat": true,
               "note": "The Open button is on this call's card in the chat; nothing was pulled to the front."})
    } else {
        json!({"error": format!("unknown route: {}", arg_str(&args, "route")), "routes": ROUTES})
    };
    text(tool_json(&out, arg_bool(&args, "pretty")))
}

async fn ducky_ui_list_targets(args: Value) -> Value {
    let out = match app() {
        Ok(api) => {
            let ask = json!({"route": arg_str(&args, "route").trim(), "query": arg_str(&args, "query").trim(), "visible_only": arg_bool(&args, "visible_only")});
            panel_rpc(api, "list_targets", params(ask), BUDGET).await
        }
        Err(out) => out,
    };
    text(tool_json(&out, arg_bool(&args, "pretty")))
}

/// `_clean_target`: an id, or `{role, name, within, text, nth}` for things with no id.
fn clean_target(raw: &Value) -> Option<Value> {
    match raw {
        Value::String(s) => Some(s.trim()).filter(|s| !s.is_empty()).map(Value::from),
        Value::Object(raw) => {
            let mut out = Map::new();
            for key in TARGET_KEYS {
                let value = raw.get(key).unwrap_or(&Value::Null);
                let kept = match key {
                    "within" => clean_target(value),
                    "nth" => value.as_i64().filter(|n| *n >= 0).map(Value::from),
                    _ => value.as_str().map(str::trim).filter(|s| !s.is_empty()).map(Value::from),
                };
                if let Some(kept) = kept {
                    out.insert(key.into(), kept);
                }
            }
            ["id", "role", "name", "text"].iter().any(|k| out.contains_key(*k)).then_some(Value::Object(out))
        }
        _ => None,
    }
}

/// `_clean_action`.
fn clean_action(raw: &Value) -> Option<Value> {
    let id = arg_str(raw, "id").trim().to_string();
    let args = if raw["args"].is_object() { raw["args"].clone() } else { json!({}) };
    (raw.is_object() && !id.is_empty()).then(|| json!({"id": id, "args": args}))
}

fn chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `_normalize_walkthrough_steps`.
fn walkthrough_steps(steps: &[Value]) -> Result<Vec<Value>, String> {
    let mut cleaned = Vec::new();
    for step in steps {
        if !step.is_object() {
            return Err("each step must be an object".into());
        }
        let Some(target) = clean_target(&step["target"]) else { return Err("each step needs target".into()) };
        let tid = match &target {
            Value::String(s) => s.clone(),
            _ => ["id", "name", "text"].iter().find_map(|k| target.get(*k).filter(|v| truthy(v))).and_then(Value::as_str).unwrap_or_default().to_string(),
        };
        let title = arg_str(step, "title").trim().to_string();
        let body = if truthy(&step["body"]) { arg_str(step, "body") } else { arg_str(step, "label") }.trim().to_string();
        let advance = if step["advance"] == "require_click" || truthy(&step["require_click"]) { "require_click" } else { "next" };
        let mode = arg_str(step, "mode").trim().to_lowercase();
        let mode = if mode == "circle" { "circle" } else { "rect" };
        let first = |a: &str, b: String, c: &str| [a.to_string(), b, c.to_string()].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
        let mut row = json!({
            "target": target, "title": first(&title, chars(&body, 48), &tid), "body": first(&body, title.clone(), &tid),
            "advance": advance, "mode": mode,
        });
        let nav = arg_str(step, "navigate").trim().to_string();
        if !nav.is_empty() {
            row["navigate"] = nav.into();
            let item = arg_str(step, "item_id").trim().to_string();
            if !item.is_empty() {
                row["item_id"] = item.into();
            }
        }
        if let Some(action) = clean_action(&step["action"]) {
            row["action"] = action;
        }
        cleaned.push(row);
    }
    if cleaned.is_empty() {
        return Err("steps must be a non-empty list".into());
    }
    Ok(cleaned)
}

/// `_show_step` for a control inside the app (a `box` step never reaches here).
fn show_step(raw: &Value) -> Result<Value, String> {
    let as_dict = raw["target"].is_object();
    let name = if as_dict { String::new() } else { arg_str(raw, "target").trim().to_string() };
    let kind = arg_str(raw, "role").trim().to_lowercase();
    let mut first = if as_dict {
        clean_target(&raw["target"])
    } else if name.is_empty() {
        None
    } else if kind == "text" {
        Some(json!({"text": name}))
    } else if !kind.is_empty() {
        Some(json!({"role": kind, "name": name}))
    } else {
        Some(Value::from(name))
    };
    let within = arg_str(raw, "within").trim().to_string();
    if let Some(Value::Object(target)) = first.as_mut() {
        if !within.is_empty() && !target.contains_key("within") {
            target.insert("within".into(), within.into());
        }
    }
    let Some(first) = first else { return Err("target is required: an id from ducky_ui_list_targets, or a name with role".into()) };
    let also: Vec<Value> = raw["also"].as_array().map(|a| a.iter().take(MAX_SHOW_TARGETS - 1).filter_map(clean_target).collect()).unwrap_or_default();
    let (title, body) = (arg_str(raw, "title").trim().to_string(), arg_str(raw, "body").trim().to_string());
    if title.is_empty() && body.is_empty() {
        return Err("say what it is: title (and body) are required".into());
    }
    let route = arg_str(raw, "navigate").trim().to_string();
    if !route.is_empty() && !ROUTES.contains(&route.as_str()) {
        return Err(format!("unknown route: {route}"));
    }
    let target = if also.is_empty() { first } else { Value::Array([vec![first], also].concat()) };
    let mut step = json!({"target": target, "title": if title.is_empty() { chars(&body, 60) } else { title }, "body": body});
    let workflow_id = arg_str(raw, "workflow_id").trim().to_string();
    if !workflow_id.is_empty() {
        step["workflow_id"] = workflow_id.into();
    }
    if !route.is_empty() {
        step["navigate"] = route.into();
        let item_id = arg_str(raw, "item_id").trim().to_string();
        if !item_id.is_empty() {
            step["item_id"] = item_id.into();
        }
    }
    let action = &raw["action"];
    if action.is_object() {
        if let Some(cleaned) = clean_action(action) {
            step["action"] = cleaned;
        }
    } else if !arg_str(raw, "action").trim().is_empty() {
        let args = if raw["action_args"].is_object() { raw["action_args"].clone() } else { json!({}) };
        step["action"] = json!({"id": arg_str(raw, "action").trim(), "args": args});
    }
    if raw["click"] == true {
        step["click"] = true.into();
    }
    Ok(step)
}

fn step_error(message: String) -> Value {
    let routes = message.contains("unknown route");
    let mut out = json!({"error": message});
    if routes {
        out["routes"] = json!(ROUTES);
    }
    out
}

/// `_finish_show`: `shown: false` always says why.
fn finish_show(out: Value, count: usize) -> Value {
    let mut out = params(out);
    if out.get("error").is_some_and(truthy) {
        let why = out.get("reason").filter(|v| truthy(v)).or(out.get("error")).map(crate::store::pyjson::pystr).unwrap_or_default();
        out.insert("shown".into(), false.into());
        out.insert("reason".into(), why.into());
        return Value::Object(out);
    }
    let ok = out.get("ok").cloned().unwrap_or(true.into());
    out.insert("ok".into(), ok);
    out.insert("steps".into(), count.into());
    if out.get("shown") == Some(&Value::Bool(false)) && !out.get("reason").is_some_and(truthy) {
        let note = out.get("note").filter(|v| truthy(v)).map(crate::store::pyjson::pystr);
        out.insert("reason".into(), note.unwrap_or_else(|| "the panel gave no reason (an older panel build)".into()).into());
    }
    Value::Object(out)
}

/// `show` for steps inside the app.
async fn show(args: &Value) -> Value {
    let mut plan = Vec::new();
    if !arg_str(args, "target").trim().is_empty() || !arg_str(args, "role").trim().is_empty() {
        let mut raw = args.clone();
        raw["click"] = arg_bool(args, "click").into();
        match show_step(&raw) {
            Ok(step) => plan.push(step),
            Err(message) => return step_error(message),
        }
    }
    let steps = args["steps"].as_array().cloned().unwrap_or_default();
    for (i, raw) in steps.iter().take(MAX_SHOW_STEPS).enumerate() {
        if !raw.is_object() {
            return json!({"error": format!("steps[{i}] must be an object")});
        }
        match show_step(raw) {
            Ok(step) => plan.push(step),
            Err(message) => return step_error(format!("steps[{i}]: {message}")),
        }
    }
    if plan.is_empty() {
        return json!({"error": "target is required (or steps, or a box): an id from ducky_ui_list_targets, a name with role, or box {x, y, w, h}"});
    }
    let count = plan.len();
    let wait = arg_bool(args, "wait");
    let mut ask = if count > 1 { json!({"steps": plan}) } else { plan.remove(0) };
    ask["wait"] = wait.into();
    let out = match app() {
        Ok(api) => panel_rpc(api, "show", params(ask), if wait { SHOW_CLOSE } else { BUDGET }).await,
        Err(out) => out,
    };
    finish_show(out, count)
}

async fn ducky_ui_show(args: Value) -> Value {
    text(tool_json(&show(&args).await, arg_bool(&args, "pretty")))
}

async fn ducky_walkthrough_run(args: Value) -> Value {
    let out = match args["steps"].as_array().filter(|s| !s.is_empty()).map(|s| walkthrough_steps(s)) {
        None => json!({"error": "steps must be a non-empty list"}),
        Some(Err(message)) => json!({"error": message}),
        Some(Ok(cleaned)) => {
            let out = match app() {
                Ok(api) => panel_rpc(api, "walkthrough_run", params(json!({"steps": cleaned})), WALKTHROUGH).await,
                Err(out) => out,
            };
            match out {
                Value::Object(mut out) if !out.get("error").is_some_and(truthy) => {
                    out.insert("steps".into(), cleaned.into());
                    Value::Object(out)
                }
                out => out,
            }
        }
    };
    text(tool_json(&out, arg_bool(&args, "pretty")))
}

/// `POST` one panel call to the page server and parse its answer.
async fn page_call(method: &str, body: String) -> Result<Value, String> {
    let port = crate::workflows::nodes::files::page_port(&crate::app_data_dir());
    let reply = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/__panel_api/{method}"))
        .header("Content-Type", "application/json")
        .body(body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let raw = reply.text().await.map_err(|e| e.to_string())?;
    serde_json::from_str(&raw).map_err(|e| e.to_string())
}

/// The picker runs in the app window's process, so the queued answer goes there
/// (`/__panel_api/queue_file_pick` on the page server); that side checks the files.
async fn ducky_ui_queue_file_pick(args: Value) -> Value {
    let paths = args["paths"].as_array().cloned().unwrap_or_default();
    let body = json!({"args": [paths, arg_bool(&args, "cancel")]}).to_string();
    let out = match page_call("queue_file_pick", body).await {
        Ok(out) if out["result"].is_object() => out["result"].clone(),
        Ok(out) => out,
        Err(err) => json!({"ok": false, "error": format!("Ducky's window did not answer: {err}")}),
    };
    text(tool_json(&out, arg_bool(&args, "pretty")))
}

async fn open_languages(api: &Api) -> Value {
    panel_rpc(api, "navigate", params(json!({"route": "settings.languages"})), BUDGET).await
}

async fn ducky_i18n_list_languages(args: Value) -> Value {
    let opened = match app() {
        Ok(api) => open_languages(api).await,
        Err(out) => out,
    };
    let out = json!({"opened": opened, "note": "UI languages are managed in Settings → Languages (Translation plugin). Enable it in Settings → Store if the tab is missing."});
    text(tool_json(&out, arg_bool(&args, "pretty")))
}

async fn ducky_i18n_set_language(args: Value) -> Value {
    let (opened, spot) = match app() {
        Ok(api) => {
            let opened = open_languages(api).await;
            let label = format!("Pick {}", arg_str(&args, "lang")).trim().to_string();
            let spot = json!({"target_id": "settings.tab.languages", "mode": "circle", "label": label, "ttl_ms": 8000, "require_click": false});
            (opened, panel_rpc(api, "spotlight", params(spot), BUDGET).await)
        }
        Err(out) => (out.clone(), out),
    };
    let out = json!({"opened": opened, "spotlight": spot, "note": "Choose or add the language in Settings → Languages (Translation plugin)."});
    text(tool_json(&out, arg_bool(&args, "pretty")))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_plugin_panel_goes_to_python() {
        assert!(!super::runs_here("ducky_ui_navigate", &json!({"route": " plugin_panel "})));
        assert!(super::runs_here("ducky_ui_navigate", &json!({"route": "settings"})));
        assert!(super::runs_here("ducky_ui_list_targets", &json!({})));
    }

    #[test]
    fn a_show_on_another_window_goes_to_python() {
        assert!(!super::runs_here("ducky_ui_show", &json!({"box": {"x": 0, "y": 0, "w": 1, "h": 1}})));
        assert!(!super::runs_here("ducky_ui_show", &json!({"steps": [{"target": "a"}, {"box": {}}]})));
        assert!(super::runs_here("ducky_ui_show", &json!({"target": "a", "box": null, "steps": [{"box": null}]})));
    }

    #[test]
    fn show_steps_are_cleaned_as_python_cleans_them() {
        let step = super::show_step(&json!({"target": " Save ", "role": "Button", "within": "wf", "also": ["b", "", {"nth": 1}], "body": "Saves it all",
                                             "navigate": "workflows", "item_id": " w1 ", "action": "add", "action_args": 3, "click": true})).unwrap();
        assert_eq!(step, json!({"target": [{"role": "button", "name": "Save", "within": "wf"}, "b"], "title": "Saves it all", "body": "Saves it all",
                                "navigate": "workflows", "item_id": "w1", "action": {"id": "add", "args": {}}, "click": true}));
        assert_eq!(super::show_step(&json!({"target": "x", "title": "t", "navigate": "nowhere"})), Err("unknown route: nowhere".into()));
        assert!(super::show_step(&json!({"target": "x"})).unwrap_err().starts_with("say what it is"));
        assert!(super::show_step(&json!({"role": "button", "title": "t"})).unwrap_err().starts_with("target is required"));
    }

    #[test]
    fn walkthrough_steps_fill_title_and_body() {
        let got = super::walkthrough_steps(&[json!({"target": {"name": "Run", "nth": -1}, "label": "Runs the flow", "require_click": 1, "mode": "CIRCLE"})]).unwrap();
        assert_eq!(got, vec![json!({"target": {"name": "Run"}, "title": "Runs the flow", "body": "Runs the flow", "advance": "require_click", "mode": "circle"})]);
        assert_eq!(super::walkthrough_steps(&[json!({"target": {"nth": 2}})]), Err("each step needs target".into()));
        assert_eq!(super::walkthrough_steps(&[json!("a")]), Err("each step must be an object".into()));
    }

    #[test]
    fn a_failed_show_says_why() {
        assert_eq!(super::finish_show(json!({"error": "timeout", "timed_out": true}), 1), json!({"error": "timeout", "timed_out": true, "shown": false, "reason": "timeout"}));
        assert_eq!(super::finish_show(json!({"shown": false}), 2), json!({"shown": false, "ok": true, "steps": 2, "reason": "the panel gave no reason (an older panel build)"}));
    }
}
