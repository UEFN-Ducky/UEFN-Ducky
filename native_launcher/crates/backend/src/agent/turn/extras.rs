//! Small turn helpers: the exact-block prompt dedupe (`prompt_dedupe.py`), which gateways
//! get the slim prompt (`local_slim.py`), the thinking-effort ids and menu
//! (`thinking_effort.py`) and the run's mode check (`run_context.py`).

use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, truthy};

pub const DEFAULT_MIN_CHARS: usize = 80;

/// Blank-line separated blocks; a fenced ``` region is one block.
fn split_blocks(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut buf: Vec<&str> = Vec::new();
    let mut in_fence = false;
    let flush = |buf: &mut Vec<&str>, blocks: &mut Vec<String>| {
        if !buf.is_empty() {
            blocks.push(buf.join("\n"));
            buf.clear();
        }
    };
    for line in text.split('\n') {
        let stripped = line.trim();
        if stripped.starts_with("```") {
            if in_fence {
                buf.push(line);
                flush(&mut buf, &mut blocks);
            } else {
                flush(&mut buf, &mut blocks);
                buf.push(line);
            }
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            buf.push(line);
        } else if stripped.is_empty() {
            flush(&mut buf, &mut blocks);
        } else {
            buf.push(line);
        }
    }
    flush(&mut buf, &mut blocks);
    blocks
}

/// `dedupe_exact_blocks`: the first of each exact block of `min_chars` or more is kept,
/// shorter repeats stay; line ends become `\n`.
pub fn dedupe_exact_blocks(text: &str, min_chars: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let blocks = split_blocks(&normalized);
    if blocks.len() < 2 {
        return normalized;
    }
    let mut seen = std::collections::HashSet::new();
    let kept: Vec<&String> = blocks.iter().filter(|b| b.chars().count() < min_chars || seen.insert(b.as_str())).collect();
    kept.iter().map(|b| b.as_str()).collect::<Vec<_>>().join("\n\n")
}

/// Settings' `prompt_dedupe_exact_blocks`: a turn sends each long block of a message once.
pub fn dedupe_on(fields: &Map<String, Value>) -> bool {
    fields.get("prompt_dedupe_exact_blocks").is_some_and(truthy)
}

/// What a turn sends with the setting on (the send in `routing.py`): the person's messages in
/// `history` with each exact block of [`DEFAULT_MIN_CHARS`] or more once. Only the copy the
/// model gets: the saved rows keep what the person wrote.
pub fn dedupe_history(history: Vec<Value>) -> Vec<Value> {
    let once = |text: &str| dedupe_exact_blocks(text, DEFAULT_MIN_CHARS);
    history
        .into_iter()
        .map(|mut row| {
            if row["role"] != "user" {
                return row;
            }
            if let Some(text) = row["content"].as_str().map(once) {
                row["content"] = json!(text);
            } else if let Some(parts) = row.get_mut("content").and_then(Value::as_array_mut) {
                for part in parts.iter_mut().filter(|p| p["type"] == "text") {
                    if let Some(text) = part["text"].as_str().map(once) {
                        part["text"] = json!(text);
                    }
                }
            }
            row
        })
        .collect()
}

/// `provider_wants_local_slim`: Ollama, and gateways whose registration asks for
/// `slim_prompt=True` or has `cache_mode` "local".
pub fn provider_wants_local_slim(provider: &str, registration: Option<&Value>) -> bool {
    let name = provider.trim().to_lowercase();
    if name.is_empty() {
        return false;
    }
    if name == "ollama" {
        return true;
    }
    let Some(reg) = registration.filter(|r| r.is_object()) else { return false };
    reg["slim_prompt"] == true || (truthy(&reg["cache_mode"]) && pystr(&reg["cache_mode"]).trim().to_lowercase() == "local")
}

pub fn normalize_thinking_effort(value: &str) -> String {
    let v = value.trim().to_lowercase();
    if matches!(v.as_str(), "" | "off" | "none" | "0") { "off".into() } else { v }
}

fn level_id(row: &Value) -> String {
    if !row.is_object() || !truthy(&row["id"]) {
        return String::new();
    }
    pystr(&row["id"]).trim().to_lowercase()
}

/// `ensure_thinking_menu`: a copy with Off first, or None when the gateway sent no levels.
pub fn ensure_thinking_menu(menu: &Value) -> Option<Value> {
    let raw = menu.get("levels")?.as_array().filter(|l| !l.is_empty())?;
    let mut levels: Vec<Value> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in raw {
        let lid = level_id(item);
        if lid.is_empty() || seen.contains(&lid) {
            continue;
        }
        seen.insert(lid.clone());
        let mut row: Map<String, Value> = item.as_object().cloned().unwrap_or_default();
        row.insert("id".into(), json!(lid));
        if lid == "off" && row.get("thinking_tokens").is_none_or(Value::is_null) {
            row.insert("thinking_tokens".into(), json!(0));
            row.entry("label").or_insert(json!("Off"));
            row.entry("hint").or_insert(json!("No extended thinking"));
        }
        levels.push(Value::Object(row));
    }
    if levels.is_empty() {
        return None;
    }
    if !seen.contains("off") {
        levels.insert(0, json!({"id": "off", "label": "Off", "thinking_tokens": 0, "hint": "No extended thinking"}));
    }
    let mut out = menu.as_object()?.clone();
    out.insert("levels".into(), Value::from(levels));
    out.entry("lo").or_insert(json!("Faster"));
    out.entry("hi").or_insert(json!("Smarter"));
    Some(Value::Object(out))
}

/// `run_context.validate_mode`. The mode itself is passed down the turn (`TurnConfig`), not
/// held in a context variable.
pub fn validate_mode(value: &str) -> Result<&str, &'static str> {
    if matches!(value, "agent" | "ask" | "plan") { Ok(value) } else { Err("Invalid agent mode") }
}

/// The parity probe: `texts` deduped, `slim` [provider, registration] cases, `efforts`,
/// `menus` and `modes`.
pub fn probe(body: &Value) -> Value {
    let list = |k: &str| body[k].as_array().cloned().unwrap_or_default();
    let min = body["min_chars"].as_u64().map_or(DEFAULT_MIN_CHARS, |m| m as usize);
    json!({
        "texts": list("texts").iter().map(|t| dedupe_exact_blocks(t.as_str().unwrap_or(""), min)).collect::<Vec<_>>(),
        "slim": list("slim").iter().map(|c| provider_wants_local_slim(c[0].as_str().unwrap_or(""), Some(&c[1]))).collect::<Vec<_>>(),
        "efforts": list("efforts").iter().map(|e| normalize_thinking_effort(e.as_str().unwrap_or(""))).collect::<Vec<_>>(),
        "menus": list("menus").iter().map(|m| ensure_thinking_menu(m).unwrap_or(Value::Null)).collect::<Vec<_>>(),
        "modes": list("modes").iter().map(|m| m.as_str().is_some_and(|m| validate_mode(m).is_ok())).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupe_keeps_first_paste_and_short_repeats() {
        let big = "A".repeat(80);
        assert_eq!(dedupe_exact_blocks(&format!("{big}\n\n{big}"), 80), big);
        assert_eq!(dedupe_exact_blocks("ok\n\nok", 80), "ok\n\nok");
        let fenced = format!("```\n{}\n```", "x".repeat(80));
        assert_eq!(dedupe_exact_blocks(&format!("{fenced}\n\n{fenced}"), 80), fenced);
        assert_eq!(dedupe_exact_blocks(&format!("{big}\r\n\r\n{big}"), 80), big);
    }

    #[test]
    fn the_setting_dedupes_only_the_persons_messages() {
        assert!(dedupe_on(&Map::from_iter([("prompt_dedupe_exact_blocks".to_string(), json!(true))])));
        assert!(!dedupe_on(&Map::from_iter([("prompt_dedupe_exact_blocks".to_string(), json!(false))])));
        assert!(!dedupe_on(&Map::new()));
        let big = "B".repeat(90);
        let twice = format!("{big}\n\n{big}");
        let rows = vec![
            json!({"role": "user", "content": twice}),
            json!({"role": "user", "content": [{"type": "text", "text": twice}, {"type": "image", "text": twice}]}),
            json!({"role": "assistant", "content": twice}),
        ];
        let out = dedupe_history(rows);
        assert_eq!(out[0]["content"], json!(big));
        assert_eq!(out[1]["content"][0]["text"], json!(big));
        assert_eq!(out[1]["content"][1]["text"], json!(twice), "only text parts");
        assert_eq!(out[2]["content"], json!(twice), "the model's own replies are sent as they are");
    }

    #[test]
    fn slim_effort_menu_and_mode() {
        assert!(provider_wants_local_slim(" Ollama ", None));
        assert!(provider_wants_local_slim("x", Some(&json!({"slim_prompt": true}))));
        assert!(provider_wants_local_slim("x", Some(&json!({"cache_mode": " LOCAL "}))));
        assert!(!provider_wants_local_slim("anthropic", Some(&json!({"cache_mode": "cached"}))));
        assert!(!provider_wants_local_slim("", None));
        assert_eq!(normalize_thinking_effort(" NONE "), "off");
        assert_eq!(normalize_thinking_effort("xhigh"), "xhigh");
        let menu = ensure_thinking_menu(&json!({"levels": [{"id": "Low"}, {"id": "low"}, {"id": ""}]})).unwrap();
        assert_eq!(menu, json!({"levels": [{"id": "off", "label": "Off", "thinking_tokens": 0, "hint": "No extended thinking"}, {"id": "low"}], "lo": "Faster", "hi": "Smarter"}));
        assert_eq!(ensure_thinking_menu(&json!({"levels": []})), None);
        assert!(validate_mode("plan").is_ok() && validate_mode("Plan").is_err());
    }
}
