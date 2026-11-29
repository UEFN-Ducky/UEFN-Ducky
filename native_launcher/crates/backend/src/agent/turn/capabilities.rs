//! What a model or backend can do (`model_capabilities.py`, `batch_backends.py`) and the
//! destructive-call approval rule (`toolsets/destructive.allow_destructive_execution`).
//!
//! The other small agent modules already live here: `tool_result_compact` is
//! `format::tool_result_max`, `mcp_content` is `mcp::nested`, `toolsets/destructive` and
//! `toolsets/excluded` are `toolsets::DESTRUCTIVE_TOOLS` / `EXCLUDED_TOOLS`. `tool_router.py`
//! only re-exports toolsets: dead, delete in R7.4.

use serde_json::{json, Value};

use super::pricing::Models;
use crate::store::pyjson::truthy;

fn flag(models: &Models, provider: &str, model: &str, key: &str) -> bool {
    models.info(provider, model).is_some_and(|row| truthy(&row[key]))
}

pub fn supports_vision(models: &Models, provider: &str, model: &str) -> bool {
    flag(models, provider, model, "supports_vision")
}

pub fn supports_tools(models: &Models, provider: &str, model: &str) -> bool {
    flag(models, provider, model, "supports_tools")
}

pub fn supports_web_search(models: &Models, provider: &str, model: &str) -> bool {
    flag(models, provider, model, "supports_web_search")
}

pub fn model_in_cache(models: &Models, provider: &str, model: &str) -> bool {
    models.info(provider, model).is_some()
}

/// One-shot / batch completion works on this backend: Ducky, a registered API gateway
/// (`gateways` = `gateway_providers()`), or a coding agent whose registration opts in
/// with `supports_batch_complete` (complete_one_shot alone is a CLI agent: no).
pub fn supports_batch_complete(provider: &str, gateways: &[String], registration: Option<&Value>) -> bool {
    let name = provider.trim().to_lowercase().replace('-', "_");
    if name.is_empty() || name == "ducky" || gateways.contains(&name) {
        return true;
    }
    registration.is_some_and(|reg| truthy(&reg["supports_batch_complete"]))
}

/// Never auto-approve: nothing pending runs, else only a yes from the approver.
pub fn allow_destructive_execution<T>(pending: &[T], approve: Option<&dyn Fn(&[T]) -> bool>) -> bool {
    pending.is_empty() || approve.is_some_and(|ask| ask(pending))
}

pub fn probe(body: &Value) -> Value {
    let models = Models::from_doc(&body["models"]);
    let list = |key: &str| body[key].as_array().cloned().unwrap_or_default();
    let caps: Vec<Value> = list("queries")
        .iter()
        .map(|q| {
            let (p, m) = (q[0].as_str().unwrap_or(""), q[1].as_str().unwrap_or(""));
            json!([supports_vision(&models, p, m), supports_tools(&models, p, m), supports_web_search(&models, p, m), model_in_cache(&models, p, m)])
        })
        .collect();
    let gateways: Vec<String> = list("gateways").iter().filter_map(|g| g.as_str().map(str::to_string)).collect();
    let registrations = &body["registrations"];
    let batch: Vec<bool> = list("backends")
        .iter()
        .map(|b| b.as_str().unwrap_or(""))
        .map(|b| {
            let key = b.trim().to_lowercase().replace('-', "_");
            supports_batch_complete(b, &gateways, registrations.get(&key).filter(|r| !r.is_null()))
        })
        .collect();
    let destructive: Vec<bool> = list("approvals")
        .iter()
        .map(|a| {
            let pending: Vec<Value> = a[0].as_array().cloned().unwrap_or_default();
            let answer = a[1].as_bool();
            let ask = move |_: &[Value]| answer.unwrap_or(false);
            allow_destructive_execution(&pending, answer.map(|_| &ask as &dyn Fn(&[Value]) -> bool))
        })
        .collect();
    json!({"caps": caps, "batch": batch, "destructive": destructive})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_flags_come_from_the_listed_row() {
        let models = Models::from_doc(&json!({"Anthropic": [{"id": "m", "supports_vision": true}]}));
        assert!(supports_vision(&models, " anthropic ", "m"));
        assert!(!supports_tools(&models, "anthropic", "m"));
        assert!(model_in_cache(&models, "anthropic", "m"));
        assert!(!model_in_cache(&models, "anthropic", "other"));
    }

    #[test]
    fn batch_needs_a_gateway_or_an_opt_in() {
        let gateways = vec!["openai_compat".to_string()];
        assert!(supports_batch_complete("", &gateways, None));
        assert!(supports_batch_complete("Ducky", &gateways, None));
        assert!(supports_batch_complete("OpenAI-Compat", &gateways, None));
        assert!(!supports_batch_complete("claude", &gateways, Some(&json!({"complete_one_shot": true}))));
        assert!(supports_batch_complete("claude", &gateways, Some(&json!({"supports_batch_complete": true}))));
    }

    #[test]
    fn destructive_calls_need_a_yes() {
        let yes = |_: &[i32]| true;
        let no = |_: &[i32]| false;
        assert!(allow_destructive_execution::<i32>(&[], None));
        assert!(!allow_destructive_execution(&[1], None));
        assert!(allow_destructive_execution(&[1], Some(&yes)));
        assert!(!allow_destructive_execution(&[1], Some(&no)));
    }
}
