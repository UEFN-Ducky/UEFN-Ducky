//! The Custom code panel methods (`panel_api_automations.py`): check draft code as it is
//! typed, approve a reviewed node, and check an If / Expression condition.

use std::sync::Arc;

use serde_json::{json, Value};

use super::code_check::{check, code_sha};
use super::graph::text;
use super::runner::Fields;
use super::store::{approve_code, get_workflow, CODE_TYPE, LOCAL};
use crate::api::Api;

/// `check_workflow_node_code`: problems in draft code (nothing runs, nothing saved).
pub async fn check_workflow_node_code(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let code = text(args.get("code"));
    tokio::task::spawn_blocking(move || check(&code)).await.map_err(|e| e.to_string())
}

/// `approve_workflow_node_code`: the person read this exact code and lets it run on its own.
pub async fn approve_workflow_node_code(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (wid, nid, wanted) = (text(args.get("workflow_id")), text(args.get("node_id")), text(args.get("code_sha")));
    let Some(wf) = get_workflow(&api, &wid).await? else { return Ok(json!({"ok": false, "error": "workflow not found"})) };
    let node = wf["graph"]["nodes"].as_array().into_iter().flatten().find(|n| text(n.get("id")) == nid).cloned();
    let Some(node) = node.filter(|n| n["type"] == CODE_TYPE) else {
        return Ok(json!({"ok": false, "error": "That node isn't Custom code in the saved workflow; save first."}));
    };
    if Some(text(wf["owner"].get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| LOCAL.into()) != LOCAL {
        return Ok(json!({"ok": false, "error": "Custom code runs in Local workflows for now."}));
    }
    let sha = code_sha(&text(node["config"].get("code")));
    if wanted.trim() != sha {
        return Ok(json!({"ok": false, "error": "The code changed since you opened it; review it again.", "code_sha": sha}));
    }
    approve_code(&api, &text(wf.get("id")), &nid, &sha, "person").await?;
    Ok(json!({"ok": true, "approved": true, "code_sha": sha}))
}

/// `check_workflow_expression`: "" when the condition parses, else what is wrong.
pub async fn check_workflow_expression(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let error = super::expr::check(&text(args.get("expression")));
    Ok(json!({"ok": error.is_empty(), "error": error}))
}
