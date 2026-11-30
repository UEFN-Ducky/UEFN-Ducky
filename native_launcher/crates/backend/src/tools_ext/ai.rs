//! `uefn/ai.py`'s `ai_generate_python`: Claude writes editor Python for a goal (with the
//! `uefn_editor_python_hints` of a topic), and `run` executes it through the listener.
//! Gated on `ANTHROPIC_API_KEY`: without it the tool says how to turn it on.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use crate::tools::core::hints::hints_for_topic;
use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;
use crate::tools_uefn::spec::{coerce, send, Arg, Simple, Ty};

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([("ai_generate_python", (|a, w| Box::pin(ai_generate_python(a, w))) as Run)])
}

const FALLBACK_MODEL: &str = "claude-sonnet-4-6";
pub const NOT_CONFIGURED: &str = "AI tools are not configured. Set the ANTHROPIC_API_KEY environment variable and `pip install anthropic` in the host environment to enable ai_generate_python.";

static ARGS: Simple = Simple {
    name: "ai_generate_python",
    command: "execute_python",
    timeout: None,
    args: &[
        Arg { name: "goal", ty: Ty::Str, nullable: false, default: None },
        Arg { name: "run", ty: Ty::Bool, nullable: false, default: Some("false") },
        Arg { name: "topic", ty: Ty::Str, nullable: false, default: Some("\"all\"") },
        Arg { name: "model", ty: Ty::Str, nullable: false, default: Some("\"\"") },
        Arg { name: "pretty", ty: Ty::Bool, nullable: false, default: Some("false") },
    ],
    params: &[],
};

fn api_key() -> Option<String> {
    std::env::var("ANTHROPIC_API_KEY").ok().filter(|key| !key.is_empty())
}

/// One Messages API call; the text blocks joined.
async fn ask(key: &str, model: &str, system: &str, user: &str) -> Result<String, String> {
    let body = json!({"model": model, "max_tokens": 4096, "system": system, "messages": [{"role": "user", "content": user}]});
    let reply = reqwest::Client::new()
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .map_err(|err| err.to_string())?;
    let status = reply.status();
    let bytes = reply.bytes().await.map_err(|err| err.to_string())?;
    let out: Value = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
    if !status.is_success() {
        return Err(out["error"]["message"].as_str().map_or_else(|| format!("Anthropic API answered {status}"), str::to_string));
    }
    let blocks = out["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "text");
    Ok(blocks.filter_map(|b| b["text"].as_str()).collect())
}

/// `_complete`: the chosen model, else once more on the fallback model.
async fn complete(key: &str, system: &str, user: &str, model: &str) -> Result<String, String> {
    let default = std::env::var("UEFN_DUCKY_AI_MODEL").unwrap_or_else(|_| "claude-opus-4-8".into());
    let chosen = if model.is_empty() { default.as_str() } else { model };
    match ask(key, chosen, system, user).await {
        Err(_) if chosen != FALLBACK_MODEL => ask(key, FALLBACK_MODEL, system, user).await,
        other => other,
    }
}

/// `_extract_code_block`: the first fenced block (```python or bare), else the text trimmed.
pub fn extract_code_block(text: &str) -> String {
    let fence = regex::Regex::new(r"(?s)```(?:python)?\s*\n(.*?)```").expect("a fixed pattern");
    fence.captures(text).map_or_else(|| text.trim().to_string(), |c| c[1].trim().to_string())
}

async fn ai_generate_python(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let mut given = Map::new();
        for arg in ARGS.args {
            given.insert(arg.name.to_string(), coerce(arg, args.get(arg.name))?);
        }
        let Some(key) = api_key() else { return Ok(NOT_CONFIGURED.to_string()) };
        let text = |name: &str| given[name].as_str().unwrap_or_default().to_string();
        let (goal, topic, model) = (text("goal"), text("topic"), text("model"));
        let system = format!(
            "You write Python to run inside the UEFN editor via execute_python. The globals unreal, actor_sub, asset_sub, level_sub, tk, get_tk_root are available; assign the final value to a variable named `result`. Output ONLY a Python code block, no prose. Follow these API notes:\n{}",
            hints_for_topic(&topic)
        );
        let raw = complete(&key, &system, &goal, &model).await?;
        let code = extract_code_block(&raw);
        if given["run"] != true {
            return Ok(tool_json(&json!({"code": code, "executed": false}), pretty));
        }
        let result = send(&identity, ARGS.command, &json!({"code": code}), None).await?;
        Ok(tool_json(&json!({"code": code, "result": result, "executed": true}), pretty))
    };
    answer(ARGS.name, out.await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_fence_is_the_code() {
        assert_eq!(extract_code_block("Here:\n```python\nresult = 1\n```\n```python\nx\n```"), "result = 1");
        assert_eq!(extract_code_block("```\nresult = 2\n```"), "result = 2");
        assert_eq!(extract_code_block("  result = 3  "), "result = 3");
    }
}
