//! Panel UI tools that ask the windows through the question broker (`panel_ui.py`,
//! `panel_i18n.py`): `ducky_ui_navigate`, `ducky_ui_list_targets` and the language pair.
//!
//! `ducky_ui_navigate` to a `plugin_panel` goes to Python ([`runs_here`]): Hand-off: plugins —
//! the panels plugins register (`ui_registry.get_contributions()["ui_panels"]`).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::panel_rest::ui_rpc;
use crate::tools::core::{arg_bool, arg_str, text, tool_json};
use crate::tools::Run;

/// `panel_rpc`'s default budget.
const BUDGET: Duration = Duration::from_secs(30);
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
        ("ducky_i18n_list_languages", |args, _| Box::pin(ducky_i18n_list_languages(args))),
        ("ducky_i18n_set_language", |args, _| Box::pin(ducky_i18n_set_language(args))),
    ])
}

/// False for a plugin's panel: Python's plugin host knows them.
pub fn runs_here(name: &str, args: &Value) -> bool {
    !(name == "ducky_ui_navigate" && arg_str(args, "route").trim() == "plugin_panel")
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
}
