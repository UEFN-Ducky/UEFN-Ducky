//! Workflows (`backend/automations/`): the saved graphs, their folders and versions, the
//! node catalog and the templates. [`methods`] are their panel calls, for the route table;
//! [`routes`] the parity tests' probes of the pure parts.

pub mod bundles;
pub mod services;
pub mod catalog;
pub mod code_check;
pub mod code_edit;
pub mod code_methods;
pub mod codegen;
pub mod expr;
pub mod finder;
pub mod grants;
pub mod graph;
pub mod js;
pub mod llm;
pub mod nodes;
pub mod runner;
pub mod scheduler;
pub mod store;
pub mod templates;
pub mod tools;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method, Reach};

/// Every workflow method this backend answers, by its name in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:literal => $module:ident :: $function:ident,)*) => {
            HashMap::from([$(($name, Method { run: |api, args| Box::pin($module::$function(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! {
        "list_workflows" => store::list_workflows,
        "get_workflow" => store::get_workflow_call,
        "save_workflow" => store::save_workflow,
        "delete_workflow" => store::delete_workflow,
        "copy_workflow" => store::copy_workflow,
        "set_workflow_folder" => store::set_workflow_folder,
        "move_workflow_folder" => store::move_workflow_folder,
        "add_workflow_folder" => store::add_workflow_folder,
        "set_workflow_run_here" => store::set_workflow_run_here,
        "clear_workflow_runs" => store::clear_workflow_runs,
        "list_workflow_versions" => store::list_workflow_versions,
        "get_workflow_version" => store::get_workflow_version,
        "export_workflow_folder" => bundles::export_workflow_folder,
        "import_workflow_bundle" => bundles::import_workflow_bundle,
        "list_workflow_nodes" => catalog::list_workflow_nodes,
        "list_workflow_templates" => templates::list_workflow_templates,
        "save_workflow_template" => templates::save_workflow_template,
        "use_workflow_template" => templates::use_workflow_template,
        "delete_workflow_template" => templates::delete_workflow_template,
        "run_workflow" => runner::run_workflow_call,
        "run_workflow_node" => runner::run_workflow_node,
        "stop_workflow" => runner::stop_workflow,
        "emit_workflow_trigger" => runner::emit_workflow_trigger,
        "workflow_run_snapshot" => runner::workflow_run_snapshot,
        "dismiss_workflow_run" => runner::dismiss_workflow_run,
        "check_workflow_node_code" => code_methods::check_workflow_node_code,
        "approve_workflow_node_code" => code_methods::approve_workflow_node_code,
        "check_workflow_expression" => code_methods::check_workflow_expression,
        "get_workflow_node_code" => code_edit::get_workflow_node_code,
        "edit_workflow_node_code" => code_edit::edit_workflow_node_code,
        "test_workflow_node" => runner::test_workflow_node,
        "keep_workflow_preview" => runner::keep_workflow_preview,
        "workflow_code_api" => codegen::workflow_code_api,
    }
}

/// The pure parts on any input a parity test makes up: `/__rs/workflows/<what>`. Some
/// start V8 (`code_check`), so the route runs this on a blocking thread.
pub fn probe(what: &str, body: &Value) -> Value {
    let arg = &body["value"];
    let enabled: HashSet<String> = body["enabled"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
    let nodes = arg.as_array().cloned().unwrap_or_default();
    match what {
        "normalize_graph" => graph::normalize_graph(arg),
        "normalize_folder" => json!(graph::normalize_folder(Some(arg))),
        "signature_of" => graph::signature_of(&nodes),
        "trigger_of" => graph::trigger_of(&nodes, &enabled),
        "keep_runs" => json!(graph::keep_runs(Some(arg))),
        "clean_pins" => graph::clean_pins(Some(arg)),
        "encode_doc" => json!(String::from_utf8_lossy(&store::encode_doc(arg))),
        "plugin_node" => catalog::plugin_node(arg, &enabled, body["role"].as_str().unwrap_or("action"), body["group"].as_str().unwrap_or_default()).unwrap_or(Value::Null),
        "clean_bundle" => bundles::clean_bundle(arg).map_or_else(|why| json!({"error": why}), |clean| json!({"bundle": clean})),
        "builtin_nodes" => json!(&*catalog::BUILTIN),
        "builtin_templates" => templates::BUILTIN.clone(),
        "evaluate" => {
            let scope = body["scope"].as_object().cloned().unwrap_or_default();
            expr::evaluate(arg.as_str().unwrap_or_default(), &scope).map_or_else(|why| json!({"error": why}), |value| json!({"value": value}))
        }
        "code_check" => code_check::check(arg.as_str().unwrap_or_default()),
        "generate" => codegen::generate(arg, body["specs"].as_object().unwrap_or(&serde_json::Map::new())),
        "dts" => json!(codegen::dts()),
        "accepts" => json!(code_edit::accepts(body["target"].as_str().unwrap_or_default(), body["source"].as_str().unwrap_or_default())),
        "check_wires" => json!(code_edit::check_wires(arg, body["specs"].as_object().unwrap_or(&serde_json::Map::new()), &HashMap::new())),
        "locked_changes" => json!(code_edit::locked_changes(&body["old"], &body["new"])),
        "fortnite_status" => runner::steps::fortnite_status(arg),
        "typed_command" => {
            let fields = |k: &str| body[k].as_object().cloned().unwrap_or_default();
            json!(grants::typed_command(body["name"].as_str().unwrap_or_default(), &fields("cfg"), &body["raw"], &fields("typed"), body["local"] == true))
        }
        "typed_args" => {
            let fields = |k: &str| body[k].as_object().cloned().unwrap_or_default();
            Value::Object(grants::typed_args(&fields("args"), &fields("wired"), &fields("outer"), body["local"] == true))
        }
        "typed_command_approved" => {
            let commands: Vec<&str> = body["commands"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let held = grants::hold(grants::Grant { typed_command: text_of(&body["typed_command"]), run_chat: text_of(&body["run_chat"]) });
            let who = held.identity();
            let approved: Vec<bool> = commands.iter().map(|c| grants::typed_command_approved(&who, c)).collect();
            let chat = grants::run_chat(&who);
            let made_up = json!({ grants::IDENTITY_KEY: "made-up" });
            let looked_up = commands.iter().any(|c| grants::typed_command_approved(&made_up, c)) || !grants::run_chat(&made_up).is_empty();
            drop(held);
            let after = commands.iter().any(|c| grants::typed_command_approved(&who, c));
            json!({"approved": approved, "run_chat": chat, "made_up": looked_up, "after_the_call": after})
        }
        "cron_due" => {
            let at = body["at"].as_f64().unwrap_or(0.0);
            json!(scheduler::local_clock(at).is_some_and(|face| scheduler::cron_due(arg.as_str().unwrap_or_default(), &face, at, body["last_run"].as_f64().unwrap_or(0.0))))
        }
        "interval_due" => json!(scheduler::interval_due(arg.as_f64().unwrap_or(0.0), body["last_run"].as_f64().unwrap_or(0.0), body["now"].as_f64().unwrap_or(0.0))),
        "due_starts" => json!(scheduler::due_starts(&nodes, body["now"].as_f64().unwrap_or(0.0), &scheduler::local_clock)),
        "due_within" => json!(scheduler::names_due_within(&nodes, body["seconds"].as_f64().unwrap_or(0.0), body["now"].as_f64().unwrap_or(0.0), &scheduler::local_clock)),
        "llm_request" => {
            let images: Vec<String> = body["images"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
            let s = |k: &str| body[k].as_str().unwrap_or_default().to_string();
            llm::request(&s("model"), &s("system"), &s("prompt"), &images).unwrap_or_else(|why| json!({"error": why}))
        }
        "literal_strings" => {
            let mut found: Vec<String> = grants::literal_strings(arg.as_str().unwrap_or_default()).into_iter().collect();
            found.sort();
            json!(found)
        }
        _ => json!({"error": format!("no probe {what}")}),
    }
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// `/workflow-media/<sig>/<token>/<name>`: a file a run linked (`files.resolve_media`).
/// ponytail: the whole file in one answer, no Range; add Range when long videos stutter.
async fn workflow_media(api: Arc<Api>, sig: String, token: String) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    let data_dir = api.repos.data_dir().to_path_buf();
    let found = tokio::task::spawn_blocking(move || nodes::files::resolve_media(&data_dir, &sig, &token)).await.unwrap_or_else(|e| Err(e.to_string()));
    let Ok(path) = found else { return (StatusCode::NOT_FOUND, "not found").into_response() };
    match tokio::fs::read(&path).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, nodes::files::content_type(&path)), (header::CACHE_CONTROL, "no-store")], bytes).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// The media links of run files, and (only under the parity tests, which mark their
/// environment) the probes.
pub fn routes(api: Arc<Api>) -> Router {
    let media = Router::new().route(
        "/workflow-media/{sig}/{token}/{name}",
        axum::routing::get(move |Path((sig, token, _name)): Path<(String, String, String)>| workflow_media(api.clone(), sig, token)),
    );
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return media;
    }
    // `{"args": {...}, "identity": {...}}` to one agent tool here, before `tools::table()` lists them.
    let tool = |Path(name): Path<String>, Json(body): Json<Value>| async move {
        let identity = body.get("identity").cloned().unwrap_or(json!({}));
        let args = if body["args"].is_object() { body["args"].clone() } else { json!({}) };
        Json(match tools::tools().get(name.as_str()) {
            Some(run) => run(args, identity).await,
            None => json!({"error": format!("{name} is not a workflow tool")}),
        })
    };
    media
        .route(
            "/__rs/workflows/{what}",
            post(|Path(what): Path<String>, Json(body): Json<Value>| async move {
                Json(tokio::task::spawn_blocking(move || probe(&what, &body)).await.unwrap_or_else(|e| json!({"error": e.to_string()})))
            }),
        )
        .route("/__rs/workflows/tool/{name}", post(tool))
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_workflow_method_is_in_the_contract() {
        for name in super::methods().keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
    }
}
