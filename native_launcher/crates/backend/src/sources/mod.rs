//! Rows plugins list into Ducky's own menus: Projects-window tabs ([`project`],
//! `project_sources.py`) and live @ / / composer rows ([`reference`],
//! `reference_sources.py`); and the Projects window itself ([`known`],
//! `known_projects.py`). The sources are the enabled plugins' `project_sources` /
//! `reference_sources` contributions; each source's rows are its plugin's panel RPC,
//! answered in the sidecar.

pub mod known;
pub mod project;
pub mod reference;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::project_paths::Known;
use crate::api::{Api, Method, Reach};
use crate::store::pyjson::{pystr, truthy};

/// `str(value or "")`.
pub(crate) fn text(value: Option<&Value>) -> String {
    match value {
        Some(value) if truthy(value) => pystr(value),
        _ => String::new(),
    }
}

/// One contribution's rows (`project_sources` or `reference_sources`) from every host,
/// once they have loaded their plugins; enabled plugins only, as the hosts list them.
/// No host running is no sources.
pub async fn sources(key: &str) -> Vec<Value> {
    let ask = || async {
        let pool = crate::plugins::pool()?;
        let asked = json!({"method": "get_uefn_plugin_contributions", "args": {}});
        Some(pool.broadcast("panel_method", asked, Duration::from_secs(10)).await)
    };
    let merged = crate::plugins::panel_methods::loaded_contributions(ask, Duration::from_millis(250)).await;
    merged.get(key).and_then(Value::as_array).cloned().unwrap_or_default()
}

/// Each source's answer, in order: `call_panel_rpc(plugin_id, rpc, {})` in its host.
/// ponytail: one after another, as Python asks; ask them together if a slow plugin shows.
pub async fn ask(sources: &[Value]) -> Vec<Result<Value, String>> {
    let Some(pool) = crate::plugins::pool() else {
        return sources.iter().map(|_| Err("the plugin host is not running".to_string())).collect();
    };
    let mut out = Vec::with_capacity(sources.len());
    for source in sources {
        out.push(pool.panel_rpc(&pystr(&source["plugin_id"]), &pystr(&source["rpc"]), json!({}), crate::plugins::PANEL_LIMIT).await);
    }
    out
}

/// `list_plugin_projects`: `(tabs, rows)` for the Projects window.
pub async fn list_plugin_projects(known: &Known) -> (Vec<Value>, Vec<Value>) {
    let sources = sources("project_sources").await;
    let replies = ask(&sources).await;
    project::listing(&sources, replies, known)
}

/// `PanelApi.list_plugin_references`: `{refs, events}`; `events` are the push types after
/// which the menu asks again.
async fn list_plugin_references() -> Result<Value, String> {
    let sources = sources("reference_sources").await;
    let replies = ask(&sources).await;
    Ok(json!({"refs": reference::listing(&sources, replies), "events": reference::refresh_events(&sources)}))
}

/// The panel calls this area answers.
pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        ("list_plugin_references", Method { run: |_api, _args| Box::pin(list_plugin_references()), reach: Reach::Anyone }),
        ("list_known_projects", Method { run: |api, args| Box::pin(known::list_known_projects(api, args)), reach: Reach::Anyone }),
    ])
}

/// Under the parity tests only: the row logic on given `sources`, each source's `rpc`
/// answered from `replies` (`{method: answer}`; `{"__raise": message}` or a method not
/// there fails that source, as a plugin that raises).
pub fn probe(function: &str, body: &Value) -> Value {
    let sources: Vec<Value> = body["sources"].as_array().cloned().unwrap_or_default();
    let replies = sources
        .iter()
        .map(|source| match body["replies"].get(pystr(&source["rpc"]).as_str()) {
            Some(Value::Object(fail)) if fail.contains_key("__raise") => Err(pystr(&fail["__raise"])),
            Some(answer) => Ok(answer.clone()),
            None => Err("no reply".to_string()),
        })
        .collect();
    let result = match function {
        "refresh_events" => json!(reference::refresh_events(&sources)),
        "references" => json!(reference::listing(&sources, replies)),
        "thumbnail_path" => json!(known::thumbnail_path(&pystr(&body["root"]))),
        "projects" => {
            let (tabs, rows) = project::listing(&sources, replies, &Known::default());
            json!([tabs, rows])
        }
        _ => return json!({"ok": false, "error": format!("unknown function: {function}")}),
    };
    json!({"ok": true, "result": result})
}

/// The parity tests' path into [`probe`].
pub fn routes(api: Arc<Api>) -> Router {
    Router::new()
        .route("/__rs/sources/{function}", post(|Path(function): Path<String>, Json(body): Json<Value>| async move { Json(probe(&function, &body)) }))
        .with_state(api)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failing_or_missing_reply_drops_only_its_source() {
        let body = json!({
            "sources": [
                {"id": "a", "rpc": "ok", "panel": "Main", "plugin_id": "one"},
                {"id": "b", "rpc": "boom", "panel": "main", "plugin_id": "two"},
                {"id": "c", "rpc": "gone", "panel": "main", "plugin_id": "three"},
            ],
            "replies": {"ok": [{"id": "x1", "label": "X"}], "boom": {"__raise": "plugin crashed"}},
        });
        let rows = probe("references", &body)["result"].clone();
        assert_eq!(rows.as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["href"], "plugin:one/main:x1");
        assert_eq!(probe("nope", &body)["ok"], false);
    }
}
