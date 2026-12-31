//! Panel UI tools that ask the windows through the question broker (`panel_ui.py`,
//! `panel_i18n.py`): `ducky_ui_navigate`, `ducky_ui_list_targets`, `ducky_ui_show`,
//! `ducky_walkthrough_run`, `ducky_ui_queue_file_pick` and the language pair.
//!
//! `ducky_ui_show` with a `box` points at another program's window: the app gives
//! [`set_window_prepare`] the finder (`tools_window::spotlight::prepare_window_show`) at its
//! start, the launcher draws the overlay, and the request waits in the broker
//! ([`ui_rpc::window_show_until`]) for its answer. Without the finder such a call does not run
//! here ([`runs_here`]).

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
const ROUTES: [&str; 28] = [
    "settings", "settings.store", "settings.general", "settings.llms", "settings.mcp", "settings.mcp_plugins",
    "settings.skills", "settings.appearance", "settings.audio", "settings.duckies", "settings.plans", "settings.memory",
    "settings.languages", "settings.log_errors", "settings.app_data", "settings.permissions", "settings.tab", "chat",
    "plugin_panel", "changes", "workflows", "skills_studio", "terminals", "plans", "project_picker", "files", "chats",
    "sandbox",
];

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("ducky_ui_navigate", (|args, _| Box::pin(ducky_ui_navigate(args))) as Run),
        ("ducky_ui_list_targets", |args, _| Box::pin(ducky_ui_list_targets(args))),
        ("ducky_ui_show", |args, who| Box::pin(ducky_ui_show(args, who))),
        ("ducky_walkthrough_run", |args, _| Box::pin(ducky_walkthrough_run(args))),
        ("ducky_ui_queue_file_pick", |args, _| Box::pin(ducky_ui_queue_file_pick(args))),
        ("ducky_i18n_list_languages", |args, _| Box::pin(ducky_i18n_list_languages(args))),
        ("ducky_i18n_set_language", |args, _| Box::pin(ducky_i18n_set_language(args))),
    ])
}

/// `prepare_window_show(steps, default_window, conv_id)`: the window found for each box step
/// and the first box drawn on a saved capture (`tools_window::spotlight`).
pub type Prepare = fn(&[Value], &str, &str) -> Value;
static PREPARE: std::sync::OnceLock<Prepare> = std::sync::OnceLock::new();

/// Box steps run here from now on.
pub fn set_window_prepare(prepare: Prepare) {
    let _ = PREPARE.set(prepare);
}

fn boxed(v: &Value) -> bool {
    v.get("box").is_some_and(|b| !b.is_null())
}

/// False for a Show me on another program's window while no [`Prepare`] is set.
pub fn runs_here(name: &str, args: &Value) -> bool {
    let on_window = boxed(args) || args["steps"].as_array().is_some_and(|steps| steps.iter().any(boxed));
    !(name == "ducky_ui_show" && on_window && PREPARE.get().is_none())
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
    let pretty = arg_bool(&args, "pretty");
    if !ROUTES.contains(&route.as_str()) {
        let out = json!({"error": format!("unknown route: {}", arg_str(&args, "route")), "routes": ROUTES});
        return text(tool_json(&out, pretty));
    }
    let item = arg_str(&args, "item_id").trim().to_string();
    let panel = if route == "plugin_panel" { Some(crate::plugins::panel_methods::plugin_panel(&item).await) } else { None };
    text(tool_json(&match panel {
        Some(panel) if truthy(&panel["error"]) => panel,
        panel => navigate_reply(&route, &item, panel.as_ref()),
    }, pretty))
}

/// `{ok, route, item_id, in_chat[, plugin_id, panel_id, title], note}`, in Python's order;
/// a plugin's panel names its item `<plugin_id>:<panel_id>`.
fn navigate_reply(route: &str, item: &str, panel: Option<&Value>) -> Value {
    let mut out = json!({"ok": true, "route": route, "item_id": item, "in_chat": true});
    if let Some(panel) = panel.and_then(Value::as_object) {
        for (key, value) in panel {
            out[key] = value.clone();
        }
        out["item_id"] = json!(format!("{}:{}", crate::store::pyjson::pystr(&panel["plugin_id"]), crate::store::pyjson::pystr(&panel["panel_id"])));
    }
    out["note"] = json!("The Open button is on this call's card in the chat; nothing was pulled to the front.");
    out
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

/// `window_spotlight.clean_box`: `{x, y, w, h}` fractions clamped into 0..1, None if unusable.
fn clean_box(raw: &Value) -> Option<Value> {
    let num = |key: &str| match raw.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    let (x, y, w, h) = (num("x")?, num("y")?, num("w")?, num("h")?);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let (w, h) = (w.min(1.0), h.min(1.0));
    let (mut x, mut y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
    if x + w > 1.0 {
        x = 1.0 - w;
    }
    if y + h > 1.0 {
        y = 1.0 - h;
    }
    Some(json!({"x": x, "y": y, "w": w, "h": h}))
}

/// `_show_step` for a `box`: a spotlight on another program's window.
fn box_step(raw: &Value) -> Result<Value, String> {
    let Some(found) = clean_box(&raw["box"]) else { return Err("box needs x, y, w, h as fractions of the window (0 to 1)".into()) };
    let (title, body) = (arg_str(raw, "title").trim().to_string(), arg_str(raw, "body").trim().to_string());
    if title.is_empty() && body.is_empty() {
        return Err("say what it is: title (and body) are required".into());
    }
    let mut step = json!({"box": found, "title": if title.is_empty() { chars(&body, 60) } else { title }, "body": body});
    if raw["click"] == true {
        step["click"] = true.into();
    }
    let window = arg_str(raw, "window").trim().to_string();
    if !window.is_empty() {
        step["window"] = window.into();
    }
    Ok(step)
}

/// `_show_step`: a control inside the app, or a `box` on another window.
fn show_step(raw: &Value) -> Result<Value, String> {
    if boxed(raw) {
        return box_step(raw);
    }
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

/// `_show_on_window`: every step carries a fraction `box`. A window that can't be shown is named
/// before a missing app is.
async fn show_on_window(app: Result<&Api, Value>, plan: Vec<Value>, window: &str, wait: bool, conv_id: &str, prepare: Prepare) -> Value {
    let count = plan.len();
    let spec = Some(window.trim()).filter(|s| !s.is_empty()).unwrap_or("uefn").to_string();
    let conv_id = conv_id.to_string();
    let prepared = tokio::task::spawn_blocking(move || prepare(&plan, &spec, &conv_id)).await.unwrap_or_else(|e| json!({"error": e.to_string()}));
    if prepared.get("error").is_some_and(truthy) {
        return finish_show(json!({"error": crate::store::pyjson::pystr(&prepared["error"])}), count);
    }
    let api = match app {
        Ok(api) => api,
        Err(out) => return finish_show(out, count),
    };
    let mut rpc = prepared["rpc"].as_object().cloned().unwrap_or_default();
    rpc.insert("wait".into(), wait.into());
    let out = ui_rpc::window_show_until(api, &rpc, if wait { SHOW_CLOSE } else { BUDGET }).await;
    let Value::Object(out) = out else { return finish_show(json!({"error": "spotlight failed"}), count) };
    if out.get("error").is_some_and(truthy) {
        return finish_show(Value::Object(out), count);
    }
    let mut merged = prepared["preview"].as_object().cloned().unwrap_or_default();
    merged.extend(out);
    finish_show(Value::Object(merged), count)
}

/// The cleaned steps of a Show me, all in the app or all on a window; Err: the tool's answer.
fn show_plan(args: &Value) -> Result<Vec<Value>, Value> {
    let mut plan = Vec::new();
    if !arg_str(args, "target").trim().is_empty() || boxed(args) || !arg_str(args, "role").trim().is_empty() {
        let mut raw = args.clone();
        raw["click"] = arg_bool(args, "click").into();
        plan.push(show_step(&raw).map_err(step_error)?);
    }
    let steps = args["steps"].as_array().cloned().unwrap_or_default();
    for (i, raw) in steps.iter().take(MAX_SHOW_STEPS).enumerate() {
        if !raw.is_object() {
            return Err(json!({"error": format!("steps[{i}] must be an object")}));
        }
        plan.push(show_step(raw).map_err(|message| step_error(format!("steps[{i}]: {message}")))?);
    }
    if plan.is_empty() {
        return Err(json!({"error": "target is required (or steps, or a box): an id from ducky_ui_list_targets, a name with role, or box {x, y, w, h}"}));
    }
    let windowed = plan.iter().filter(|step| step.get("box").is_some()).count();
    if windowed > 0 && windowed < plan.len() {
        return Err(json!({"error": "a Show me is either inside the app or on a window, not both"}));
    }
    Ok(plan)
}

/// Why this Show me would be refused before anything is shown, if it would.
pub fn show_refusal(args: &Value) -> Option<Value> {
    show_plan(args).err()
}

/// `show`: in the app, or on another program's window when [`Prepare`] is given.
async fn show(args: &Value, conv_id: &str, prepare: Option<Prepare>) -> Value {
    let mut plan = match show_plan(args) {
        Ok(plan) => plan,
        Err(refused) => return refused,
    };
    let count = plan.len();
    let wait = arg_bool(args, "wait");
    if plan[0].get("box").is_some() {
        let Some(prepare) = prepare else { return json!({"error": "desktop spotlight is not available"}) };
        return show_on_window(app().map(|api| &**api), plan, &arg_str(args, "window"), wait, conv_id, prepare).await;
    }
    let mut ask = if count > 1 { json!({"steps": plan}) } else { plan.remove(0) };
    ask["wait"] = wait.into();
    let out = match app() {
        Ok(api) => panel_rpc(api, "show", params(ask), if wait { SHOW_CLOSE } else { BUDGET }).await,
        Err(out) => out,
    };
    finish_show(out, count)
}

/// `model_picture` of a window show's annotated capture, when it is there.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn picture_of(path: &str) -> Option<Value> {
    let path = std::path::Path::new(path);
    if path.is_file() { crate::sandbox::capture::model_picture(path) } else { None }
}

async fn ducky_ui_show(args: Value, who: Value) -> Value {
    let out = show(&args, &arg_str(&who, "conv_id"), PREPARE.get().copied()).await;
    let body = text(tool_json(&out, arg_bool(&args, "pretty")));
    let path = arg_str(&out, "path").trim().to_string();
    if path.is_empty() {
        return body;
    }
    match tokio::task::spawn_blocking(move || picture_of(&path)).await.ok().flatten() {
        Some(picture) => json!({"content": [body["content"][0], picture], "isError": false}),
        None => body,
    }
}

/// `window_spotlight_replay` (`panel_api_window.py`): the chat card's Show again plays a
/// window Show me once more and does not wait for its Close.
pub async fn window_spotlight_replay(_api: std::sync::Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    Ok(show(&replay_args(&args), "", PREPARE.get().copied()).await)
}

/// The card's saved call (the method's one parameter, `args`) as `show` reads it: `steps` and
/// `box` only when they have the right shape, `click` only when it is `true`, never a wait.
fn replay_args(sent: &Map<String, Value>) -> Value {
    let raw = params(sent.get("args").cloned().unwrap_or_default());
    let text = |key: &str| raw.get(key).filter(|v| truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_default();
    let mut args = json!({
        "target": text("target"), "title": text("title"), "body": text("body"), "window": text("window"),
        "click": raw.get("click") == Some(&Value::Bool(true)), "wait": false,
    });
    if let Some(steps) = raw.get("steps").filter(|s| s.is_array()) {
        args["steps"] = steps.clone();
    }
    if let Some(found) = raw.get("box").filter(|b| b.is_object()) {
        args["box"] = found.clone();
    }
    args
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

/// `POST` one panel call to the page server on `port` and parse its answer, or why there is none.
async fn page_call(port: i64, method: &str, body: String) -> Result<Value, String> {
    let reply = crate::send_secret(reqwest::Client::new().post(format!("http://127.0.0.1:{port}/__panel_api/{method}")))
        .header("Content-Type", "application/json")
        .body(body)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Ducky's window did not answer: {e}"))?;
    let raw = reply.text().await.map_err(|e| format!("Ducky's window got this, but {}", crate::mcp::unreadable(&e)))?;
    serde_json::from_str(&raw).map_err(|e| format!("Ducky's window did not answer: {e}"))
}

/// The picker runs in the app window's process, so the queued answer goes there
/// (`/__panel_api/queue_file_pick` on the page server); that side checks the files.
async fn ducky_ui_queue_file_pick(args: Value) -> Value {
    let paths = args["paths"].as_array().cloned().unwrap_or_default();
    let body = json!({"args": [paths, arg_bool(&args, "cancel")]}).to_string();
    let port = crate::workflows::nodes::files::page_port(&crate::app_data_dir());
    let out = match page_call(port, "queue_file_pick", body).await {
        Ok(out) if out["result"].is_object() => out["result"].clone(),
        Ok(out) => out,
        Err(err) => json!({"ok": false, "error": err}),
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

    #[tokio::test]
    async fn a_damaged_answer_of_the_window_is_not_a_silent_window() {
        let app = axum::Router::new().fallback(|| async { axum::Json(json!({"ok": true})) });
        let window = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = window.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(window, app).await });
        let damaged = crate::mcp::antivirus_stand_in::before(at).await.port();
        let said = super::page_call(damaged.into(), "queue_file_pick", "{}".into()).await.unwrap_err();
        assert!(said.contains("arrived damaged") && !said.contains("did not answer"), "{said}");
        assert_eq!(super::page_call(at.port().into(), "queue_file_pick", "{}".into()).await.unwrap()["ok"], true);
    }

    /// Every request this file makes to Ducky's own port (the page server) goes through
    /// `crate::send_secret` (S2.5d): one built any other way gets the guard's 401.
    #[test]
    fn backend_calls_to_its_own_ports_carry_the_secret() {
        let code = include_str!("ui.rs").split("#[cfg(test)]").next().unwrap_or_default();
        assert_eq!(code.matches("crate::send_secret(").count(), 1, "requests wrapped in send_secret");
        assert_eq!(code.matches(".post(").count() + code.matches(".get(format!(").count(), 1, "every request built is a wrapped one");
    }

    #[test]
    fn a_plugin_panel_runs_here_and_names_its_item() {
        assert!(super::runs_here("ducky_ui_navigate", &json!({"route": " plugin_panel "})));
        assert!(super::runs_here("ducky_ui_list_targets", &json!({})));
        let panel = json!({"plugin_id": "meshy", "panel_id": "main", "title": "Meshy"});
        let out = super::navigate_reply("plugin_panel", "Meshy", Some(&panel));
        assert_eq!(serde_json::to_string(&out).unwrap(), serde_json::to_string(&json!({"ok": true, "route": "plugin_panel", "item_id": "meshy:main", "in_chat": true,
            "plugin_id": "meshy", "panel_id": "main", "title": "Meshy", "note": "The Open button is on this call's card in the chat; nothing was pulled to the front."})).unwrap());
        assert_eq!(super::navigate_reply("settings", "", None)["item_id"], "");
    }

    #[test]
    fn a_show_on_another_window_needs_its_finder() {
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
    fn a_box_is_clamped_and_its_step_says_what_it_is() {
        assert_eq!(super::clean_box(&json!({"x": "0.9", "y": -1, "w": 0.5, "h": 2})), Some(json!({"x": 0.5, "y": 0.0, "w": 0.5, "h": 1.0})));
        assert_eq!(super::clean_box(&json!({"x": 0, "y": 0, "w": 0, "h": 1})), None);
        assert_eq!(super::clean_box(&json!({"x": 0, "y": 0, "w": 1})), None);
        let step = super::show_step(&json!({"box": {"x": 0, "y": 0, "w": 1, "h": 1}, "body": "The play button", "click": true, "window": " uefn "})).unwrap();
        assert_eq!(step, json!({"box": {"x": 0.0, "y": 0.0, "w": 1.0, "h": 1.0}, "title": "The play button", "body": "The play button", "click": true, "window": "uefn"}));
        assert!(super::show_step(&json!({"box": {"x": 0}, "title": "t"})).unwrap_err().starts_with("box needs"));
    }

    fn refused(_: &[serde_json::Value], window: &str, _: &str) -> serde_json::Value {
        json!({"error": format!("no window matching '{window}'")})
    }

    #[tokio::test]
    async fn a_window_show_refuses_as_python() {
        let mixed = json!({"target": "a", "title": "t", "steps": [{"box": {"x": 0, "y": 0, "w": 1, "h": 1}, "title": "t"}]});
        assert_eq!(super::show(&mixed, "", Some(refused as super::Prepare)).await, json!({"error": "a Show me is either inside the app or on a window, not both"}));
        let boxed = json!({"box": {"x": 0, "y": 0, "w": 1, "h": 1}, "title": "t", "window": "nope"});
        assert_eq!(super::show(&boxed, "", Some(refused as super::Prepare)).await, json!({"error": "no window matching 'nope'", "shown": false, "reason": "no window matching 'nope'"}));
    }

    fn notepad(_: &[serde_json::Value], _: &str, _: &str) -> serde_json::Value {
        json!({"rpc": {"hwnd": 5, "window": "Notepad", "steps": [{"title": "Save", "body": "", "click": false, "hwnd": 5, "anchor": {}}]},
               "preview": {"path": "/x/spotlight.png", "capture_path": "/x/spotlight.png", "media_url": "u"}})
    }

    /// The tool hands the prepared steps to the launcher (never to its own port, which went in
    /// a circle) and merges the launcher's answer with the capture.
    #[tokio::test]
    async fn a_window_show_is_drawn_by_the_launcher_and_answers_with_the_capture() {
        use crate::panel_rest::ui_rpc;
        use crate::tools_window::spotlight::launcher::SENT;
        let dir = std::env::temp_dir().join(format!("ducky-show-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = crate::api::Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        SENT.with(|s| s.borrow_mut().clear());
        let plan = vec![json!({"box": {"x": 0, "y": 0, "w": 0.5, "h": 0.5}, "title": "Save", "body": "", "window": "notepad"})];
        let launcher = async {
            for _ in 0..1000 {
                let event = SENT.with(|s| s.borrow_mut().pop());
                if let Some(event) = event {
                    assert_eq!((event["hwnd"].clone(), event["wait"].clone(), event["steps"][0]["title"].clone()), (json!(5), json!(true), json!("Save")));
                    let closed = json!({"ok": true, "shown": true, "hwnd": 5, "window": "Notepad", "step": 1, "steps": 1, "reason": "done"});
                    assert!(ui_rpc::spotlight_answer(&api, ui_rpc::SPOTLIGHT_CLOSED, &json!([event["id"], closed])).await);
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            false
        };
        if cfg!(windows) {
            let (out, answered) = tokio::join!(super::show_on_window(Ok(&*api), plan, "", true, "", notepad), launcher);
            assert!(answered, "the launcher got the spotlight");
            assert_eq!(out, json!({"path": "/x/spotlight.png", "capture_path": "/x/spotlight.png", "media_url": "u",
                                   "ok": true, "shown": true, "hwnd": 5, "window": "Notepad", "step": 1, "steps": 1, "reason": "done"}));
        } else {
            let out = super::show_on_window(Ok(&*api), plan, "", true, "", notepad).await;
            let note = crate::tools_window::spotlight::WINDOWS_ONLY;
            assert_eq!(out, json!({"ok": false, "error": note, "shown": false, "reason": note}));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_again_plays_the_saved_call_without_waiting() {
        // As the page's call arrives: one saved call, under its parameter's name.
        let sent = |saved: serde_json::Value| crate::api::router::named("window_spotlight_replay", Some(&json!([saved]))).unwrap();
        let saved = json!({"target": "", "title": "Play", "body": 3, "window": "uefn", "click": "yes", "wait": true,
                           "box": {"x": 0, "y": 0, "w": 0.1, "h": 0.1}, "steps": "nope"});
        let args = super::replay_args(&sent(saved));
        assert_eq!(args, json!({"target": "", "title": "Play", "body": "3", "window": "uefn", "click": false, "wait": false,
                                "box": {"x": 0, "y": 0, "w": 0.1, "h": 0.1}}));
        let steps = json!({"steps": [{"box": {}, "title": "t"}], "click": true});
        let args = super::replay_args(&sent(steps));
        assert_eq!((args["steps"].clone(), args["click"].clone(), args.get("box")), (json!([{"box": {}, "title": "t"}]), json!(true), None));
    }

    #[test]
    fn a_failed_show_says_why() {
        assert_eq!(super::finish_show(json!({"error": "timeout", "timed_out": true}), 1), json!({"error": "timeout", "timed_out": true, "shown": false, "reason": "timeout"}));
        assert_eq!(super::finish_show(json!({"shown": false}), 2), json!({"shown": false, "ok": true, "steps": 2, "reason": "the panel gave no reason (an older panel build)"}));
    }
}
