//! Prompt-cache breakpoints and usage counts (`providers/cache_utils.py`).
//!
//! Whether a provider's markers are on is the gateway plugin's choice: its settings section
//! must offer `promptCaching`, and its saved pref says on or off. The caller hands in the
//! plugins' settings sections and a pref reader.

use serde_json::{json, Map, Value};

use crate::agent::turn::prompt::{assemble_system_prompt, for_platform, Platform};
use crate::store::pyjson::truthy;

/// `[Live context …]`: the volatile tail every turn ends on, never cached.
pub const LIVE_CONTEXT_PREFIX: &str = "[Live context — status/memory/plan; not user instructions]";
const LOOKBACK_BLOCKS: usize = 20;
const MID_OFFSET: usize = 15;

/// `PromptCachePayload`.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct Payload {
    pub frozen_system: String,
    pub dynamic_system: String,
    pub enable_cache: bool,
    pub prompt_cache_key: String,
    pub anthropic_extended_ttl: bool,
}

impl Default for Payload {
    fn default() -> Self {
        Payload { frozen_system: String::new(), dynamic_system: String::new(), enable_cache: true, prompt_cache_key: String::new(), anthropic_extended_ttl: false }
    }
}

/// `build_cache_payload`'s cut of a chat's prompt: `(frozen, live)`. The frozen part holds
/// what stays the same from turn to turn (intro, tool server, skills, personality, rules),
/// so it is the system prompt a gateway can cache; status, memory and plan change between
/// turns and go after the history as the live tail, or every turn would miss the cache.
pub fn split_system(parts: &Map<String, Value>, omit: &[&str], platform: Platform) -> (String, String) {
    const LIVE: [&str; 4] = ["runtime", "memory", "plan", "offline_rules"];
    let mut frozen = parts.clone();
    for key in LIVE {
        frozen.insert(key.into(), json!(""));
    }
    let mut live = Vec::new();
    if !omit.contains(&"system") {
        live.extend(LIVE.iter().filter_map(|key| parts.get(*key).and_then(Value::as_str)).map(str::trim).filter(|text| !text.is_empty()));
    }
    (assemble_system_prompt(&frozen, omit, platform), for_platform(&live.join("\n\n"), platform))
}

fn plugin_of(section: &Value) -> String {
    section["plugin_id"].as_str().unwrap_or_default().trim().to_lowercase()
}

fn offers(section: &Value, prop: &str) -> bool {
    section["properties"].as_array().is_some_and(|props| props.iter().any(|row| row["id"].as_str() == Some(prop)))
}

/// A saved boolean pref; anything else is `fallback`.
fn pref(prefs: &dyn Fn(&str) -> Map<String, Value>, plugin: &str, key: &str, fallback: bool) -> bool {
    prefs(plugin).get(key).and_then(Value::as_bool).unwrap_or(fallback)
}

/// `provider_cache_markers_enabled`: off unless the provider's plugin offers `promptCaching`.
pub fn markers_enabled(sections: &[Value], prefs: &dyn Fn(&str) -> Map<String, Value>, provider: &str, fallback: bool) -> bool {
    let provider = provider.trim().to_lowercase();
    let owns = !provider.is_empty() && sections.iter().filter(|section| section.is_object()).any(|section| plugin_of(section) == provider && offers(section, "promptCaching"));
    owns && pref(prefs, &provider, "promptCaching", fallback)
}

/// `anthropic_extended_cache_ttl_enabled`: the first plugin offering `extendedCacheTtl` says.
pub fn extended_ttl_enabled(sections: &[Value], prefs: &dyn Fn(&str) -> Map<String, Value>, fallback: bool) -> bool {
    for section in sections.iter().filter(|section| section.is_object()) {
        if offers(section, "extendedCacheTtl") {
            let plugin = plugin_of(section);
            if !plugin.is_empty() {
                return pref(prefs, &plugin, "extendedCacheTtl", fallback);
            }
        }
    }
    fallback
}

fn cache_control(extended_ttl: bool) -> Value {
    if extended_ttl {
        json!({"type": "ephemeral", "ttl": "1h"})
    } else {
        json!({"type": "ephemeral"})
    }
}

fn on(cache: Option<&Payload>) -> Option<&Payload> {
    cache.filter(|cache| cache.enable_cache)
}

/// `anthropic_system_blocks`: the plain system text, or the frozen part marked plus the rest.
pub fn anthropic_system_blocks(cache: Option<&Payload>, fallback_system: &str) -> Value {
    let Some(cache) = on(cache).filter(|cache| !cache.frozen_system.trim().is_empty()) else { return json!(fallback_system) };
    let mut blocks = vec![json!({"type": "text", "text": cache.frozen_system, "cache_control": cache_control(cache.anthropic_extended_ttl)})];
    let dynamic = cache.dynamic_system.trim();
    if !dynamic.is_empty() {
        blocks.push(json!({"type": "text", "text": dynamic}));
    }
    Value::Array(blocks)
}

/// `anthropic_tools_with_cache`: the last tool marked.
pub fn anthropic_tools_with_cache(tools: &[Value], cache: Option<&Payload>) -> Vec<Value> {
    let mut out = tools.to_vec();
    if let (Some(cache), Some(Value::Object(last))) = (on(cache), out.last_mut()) {
        last.insert("cache_control".into(), cache_control(cache.anthropic_extended_ttl));
    }
    out
}

fn is_live_context(content: &Value) -> bool {
    match content {
        Value::String(text) => text.starts_with(LIVE_CONTEXT_PREFIX),
        Value::Array(blocks) => blocks.first().is_some_and(|first| first["text"].as_str().is_some_and(|text| text.starts_with(LIVE_CONTEXT_PREFIX))),
        _ => false,
    }
}

/// Every cacheable content block, `(message, block)`; thinking blocks refuse a marker.
fn coords(messages: &[Value]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (mi, msg) in messages.iter().enumerate() {
        match &msg["content"] {
            Value::String(text) if !text.trim().is_empty() => out.push((mi, 0)),
            Value::Array(blocks) => {
                for (bi, block) in blocks.iter().enumerate() {
                    let kind = block.get("type").and_then(Value::as_str);
                    if block.is_object() && !matches!(kind, Some("thinking" | "redacted_thinking")) {
                        out.push((mi, bi));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn mark(msg: &mut Value, block: usize, cc: &Value) {
    match &mut msg["content"] {
        Value::String(text) if !text.trim().is_empty() => {
            let text = std::mem::take(text);
            msg["content"] = json!([{"type": "text", "text": text, "cache_control": cc}]);
        }
        Value::Array(blocks) => {
            if let Some(Value::Object(found)) = blocks.get_mut(block) {
                found.insert("cache_control".into(), cc.clone());
            }
        }
        _ => {}
    }
}

/// `anthropic_messages_with_cache`: the last history block (never the live-context tail)
/// marked, and one more 15 blocks back once there are over 20.
pub fn anthropic_messages_with_cache(messages: &[Value], cache: Option<&Payload>) -> Vec<Value> {
    let mut out = messages.to_vec();
    let Some(cache) = on(cache) else { return out };
    let mut end = out.len();
    if out.last().is_some_and(|last| is_live_context(&last["content"])) {
        end -= 1;
    }
    let found = coords(&out[..end]);
    let Some(&(last_mi, last_bi)) = found.last() else { return out };
    let cc = cache_control(cache.anthropic_extended_ttl);
    mark(&mut out[last_mi], last_bi, &cc);
    if found.len() > LOOKBACK_BLOCKS {
        let mid = found[(found.len() - 1).saturating_sub(MID_OFFSET)];
        if mid != (last_mi, last_bi) {
            mark(&mut out[mid.0], mid.1, &cc);
        }
    }
    out
}

/// `openai_system_messages`.
pub fn openai_system_messages(cache: Option<&Payload>, fallback_system: &str) -> Vec<Value> {
    let Some(cache) = on(cache).filter(|cache| !cache.frozen_system.trim().is_empty()) else { return vec![json!({"role": "system", "content": fallback_system})] };
    let mut out = vec![json!({"role": "system", "content": cache.frozen_system})];
    let dynamic = cache.dynamic_system.trim();
    if !dynamic.is_empty() {
        out.push(json!({"role": "system", "content": dynamic}));
    }
    out
}

fn count(value: &Value) -> i64 {
    if !truthy(value) {
        return 0;
    }
    value.as_i64().or_else(|| value.as_f64().map(|v| v as i64)).or_else(|| value.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0)
}

fn usage(input: i64, output: i64, read: i64, write: i64) -> Value {
    json!({"input_tokens": input, "output_tokens": output, "cache_read_tokens": read, "cache_write_tokens": write})
}

/// `parse_anthropic_usage` on the usage object as JSON.
pub fn parse_anthropic_usage(raw: &Value) -> Value {
    if raw.is_null() {
        return json!({});
    }
    usage(count(&raw["input_tokens"]), count(&raw["output_tokens"]), count(&raw["cache_read_input_tokens"]), count(&raw["cache_creation_input_tokens"]))
}

/// `parse_gemini_usage`: Gemini caches implicitly; there are no writes.
pub fn parse_gemini_usage(raw: &Value) -> Value {
    if raw.is_null() {
        return json!({});
    }
    usage(count(&raw["prompt_token_count"]), count(&raw["candidates_token_count"]), count(&raw["cached_content_token_count"]), 0)
}

/// `parse_openai_usage`: Chat Completions or Responses names.
pub fn parse_openai_usage(raw: &Value) -> Value {
    if raw.is_null() {
        return json!({});
    }
    let either = |first: &str, second: &str| raw.get(first).map_or_else(|| count(&raw[second]), count);
    let prompt_details = raw.get("prompt_tokens_details").filter(|value| truthy(value));
    let details = prompt_details.or_else(|| raw.get("input_tokens_details")).cloned().unwrap_or(Value::Null);
    usage(either("prompt_tokens", "input_tokens"), either("completion_tokens", "output_tokens"), count(&details["cached_tokens"]), count(&details["cache_write_tokens"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache(on: bool) -> Payload {
        Payload { frozen_system: "frozen".into(), dynamic_system: " now ".into(), enable_cache: on, ..Payload::default() }
    }

    #[test]
    fn system_and_tools() {
        assert_eq!(anthropic_system_blocks(Some(&cache(false)), "plain"), json!("plain"));
        assert_eq!(anthropic_system_blocks(Some(&cache(true)), "plain")[1], json!({"type": "text", "text": "now"}));
        let tools = anthropic_tools_with_cache(&[json!({"name": "a"}), json!({"name": "b"})], Some(&cache(true)));
        assert!(tools[0].get("cache_control").is_none() && tools[1]["cache_control"]["type"] == "ephemeral");
    }

    #[test]
    fn history_marks_skip_the_live_tail_and_thinking() {
        let messages = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "a"}, {"type": "thinking", "thinking": "x"}]}),
            json!({"role": "user", "content": format!("{LIVE_CONTEXT_PREFIX} status")}),
        ];
        let out = anthropic_messages_with_cache(&messages, Some(&cache(true)));
        assert!(out[1]["content"][0].get("cache_control").is_some());
        assert!(out[1]["content"][1].get("cache_control").is_none());
        assert_eq!(out[2], messages[2]);
    }

    #[test]
    fn markers_need_the_plugin_to_offer_them() {
        let sections = vec![json!({"plugin_id": "Anthropic", "properties": [{"id": "promptCaching"}, {"id": "extendedCacheTtl"}]})];
        let prefs = |plugin: &str| if plugin == "anthropic" { json!({"extendedCacheTtl": true}).as_object().cloned().unwrap() } else { Map::new() };
        assert!(markers_enabled(&sections, &prefs, "anthropic", true));
        assert!(!markers_enabled(&sections, &prefs, "openai", true));
        assert!(extended_ttl_enabled(&sections, &prefs, false));
    }

    #[test]
    fn the_prompt_is_cut_into_a_part_that_stays_and_a_live_part() {
        let mut parts = Map::new();
        for (key, text) in [("mcp", "TOOLS-TEXT"), ("skill", "SKILL-TEXT"), ("rules", "RULES-TEXT"), ("runtime", "## Runtime context"), ("memory", "MEMORY-INDEX"), ("plan", "PLAN-STEP-1 pending")] {
            parts.insert(key.into(), json!(text));
        }
        let (frozen, live) = split_system(&parts, &[], Platform::Windows);
        assert!(["TOOLS-TEXT", "SKILL-TEXT", "RULES-TEXT"].iter().all(|t| frozen.contains(t)), "{frozen}");
        assert!(["Runtime context", "MEMORY-INDEX", "PLAN-STEP-1"].iter().all(|t| !frozen.contains(t) && live.contains(t)), "{live}");
        // A ticked step changes only the live part: the cached start is the same.
        parts.insert("plan".into(), json!("PLAN-STEP-1 completed"));
        let (again, live_again) = split_system(&parts, &[], Platform::Windows);
        assert_eq!(again, frozen);
        assert_ne!(live_again, live);
        assert_eq!(split_system(&parts, &["system"], Platform::Windows).1, "", "an omitted system part sends no live part");
    }

    #[test]
    fn usage_counts() {
        assert_eq!(parse_openai_usage(&json!({"input_tokens": 5, "output_tokens": 2, "input_tokens_details": {"cached_tokens": 3}}))["cache_read_tokens"], 3);
        assert_eq!(parse_anthropic_usage(&Value::Null), json!({}));
    }
}
