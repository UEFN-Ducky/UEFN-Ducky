//! UI translation batches (`backend/tools/integrations/translation_service.py`): English
//! strings in, the model's JSON out, merged into the Translation plugin's cache. The MCP
//! tool `translate_ui_batch` and the Languages panel share [`run_translate_ui_batch`].
//!
//! The model call and the cache are handed in ([`Batch`]): the plugin LLM path
//! (`plugin_llm._complete_text`) lives with the plugin host.

use std::future::Future;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::store::pyjson::dumps;

pub const PLUGIN_ID: &str = "translation";
pub const MAX_BATCH: usize = 40;

pub const SYSTEM: &str = "You are a professional UI localizer for a desktop app (UEFN Ducky).\n\n\
You receive ONE BATCH: a JSON object. Keys and values are the SAME English UI strings.\n\
Translate EVERY value into the target language. Return ONLY JSON with the SAME keys.\n\
No markdown fences, no commentary, no missing keys.\n\n\
Rules:\n\
- Preserve placeholders like {name}, {{count}}, %s, %d\n\
- Preserve ellipses (… / ...), em-dashes, and leading/trailing whitespace shape\n\
- ALWAYS translate UI chrome labels even if they contain product words\n\
- Keep only standalone product/code tokens untranslated when the WHOLE string is just that token\n\
- Do not add quotes around values unless the source had them\n\
- Keep roughly the same length when possible (UI labels are short)\n";

fn strip_fences(text: &str) -> String {
    static FENCE: OnceLock<Regex> = OnceLock::new();
    let raw = text.trim();
    if !raw.starts_with("```") {
        return raw.to_string();
    }
    let fence = FENCE.get_or_init(|| Regex::new(r"(?i)^```(?:json)?\s*|\s*```\s*$").expect("fence pattern"));
    fence.replace_all(raw, "").trim().to_string()
}

/// The model's JSON as (translations, missing keys); an error when it is not an object,
/// holds none, or misses more than half.
pub fn parse_batch_response(text: &str, keys: &[String]) -> Result<(Map<String, Value>, Vec<String>), String> {
    let data: Value = serde_json::from_str(&strip_fences(text)).map_err(|e| e.to_string())?;
    let Value::Object(data) = data else { return Err("Translation response must be a JSON object".into()) };
    let good = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_string);
    let (mut out, mut missing) = (Map::new(), Vec::new());
    for (i, src) in keys.iter().enumerate() {
        match good(data.get(src)).or_else(|| good(data.get(&i.to_string()))) {
            Some(val) => {
                out.insert(src.clone(), Value::String(val));
            }
            None => missing.push(src.clone()),
        }
    }
    if out.is_empty() {
        return Err("No translations in model response".into());
    }
    if missing.len() as f64 > keys.len() as f64 * 0.5 {
        return Err(format!("Model missed too many keys ({}/{})", missing.len(), keys.len()));
    }
    Ok((out, missing))
}

/// The batch's keys: an object (or its JSON text) of English strings; values are ignored.
pub fn normalize_strings(strings: &Value) -> Result<Vec<String>, String> {
    let parsed;
    let strings = match strings {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text).map_err(|e| e.to_string())?;
            &parsed
        }
        other => other,
    };
    let Value::Object(map) = strings else {
        return Err("strings must be a JSON object of English → English (same keys/values)".into());
    };
    let keys: Vec<String> = map.keys().map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).fold(Vec::new(), |mut acc, k| {
        if !acc.contains(&k) {
            acc.push(k);
        }
        acc
    });
    if keys.is_empty() {
        return Err("strings is empty".into());
    }
    if keys.len() > MAX_BATCH {
        return Err("Batch too large (max 40). Split into smaller translate_ui_batch calls.".into());
    }
    Ok(keys)
}

/// The user message for one batch.
pub fn user_prompt(language: &str, keys: &[String]) -> String {
    let payload: Map<String, Value> = keys.iter().map(|k| (k.clone(), Value::String(k.clone()))).collect();
    format!(
        "Target language: {language}\nBatch size: {}\nCategory hint: UI chrome labels\n\n\
         Return ONLY JSON with the SAME keys; translate each value:\n{}",
        keys.len(),
        dumps(&Value::Object(payload))
    )
}

/// The cache after a batch: what was there (an object, else nothing) plus the new map.
pub fn merge_cache(existing: Option<Value>, mapping: &Map<String, Value>) -> Value {
    let mut merged = match existing {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    merged.extend(mapping.clone());
    Value::Object(merged)
}

/// What a run needs from the rest of the app.
pub struct Batch<'a> {
    pub plugin_enabled: bool,
    /// `_resolve_api_model`: (provider, model id), or why there is none.
    pub resolved: Result<(String, String), String>,
    /// `batch_backends.supports_batch_complete(provider)`.
    pub supports_batch: bool,
    pub require_enabled: bool,
    pub write_cache: Option<&'a (dyn Fn(Map<String, Value>) + Sync)>,
}

/// `run_translate_ui_batch`: `{ok, language, map, missing, provider, model}` or `{ok: false, error}`.
/// `complete(system, user)` asks the model; `write_cache` gets the new map to merge.
pub async fn run_translate_ui_batch<F, Fut>(language: &str, strings: &Value, batch: Batch<'_>, complete: F) -> Value
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = Result<String, String>>,
{
    let lang = language.trim();
    if lang.is_empty() {
        return json!({"ok": false, "error": "language required"});
    }
    if ["en", "eng", "english"].contains(&lang.to_lowercase().as_str()) {
        return json!({"ok": false, "error": "language must not be English"});
    }
    if batch.require_enabled && !batch.plugin_enabled {
        return json!({"ok": false, "error": "Translation plugin is disabled — enable it in Settings → Store"});
    }
    let keys = match normalize_strings(strings) {
        Ok(keys) => keys,
        Err(e) => return json!({"ok": false, "error": if e.is_empty() { "invalid strings".into() } else { e }}),
    };
    let (provider, model) = match batch.resolved {
        Ok(pm) => pm,
        Err(e) => return json!({"ok": false, "error": if e.is_empty() { "model resolve failed".into() } else { e }}),
    };
    if !batch.supports_batch {
        return json!({"ok": false, "error": format!(
            "UI translation needs an API model (Settings → LLMs gateway). \
             {provider} hangs on batch translate — change Model in Settings → Languages."
        )});
    }
    let answer = complete(SYSTEM.to_string(), user_prompt(lang, &keys)).await;
    let (mapping, missing) = match answer.and_then(|text| parse_batch_response(&text, &keys)) {
        Ok(done) => done,
        Err(e) => {
            eprintln!("run_translate_ui_batch failed ({lang}): {e}");
            let error = if e.is_empty() { "Translation failed".to_string() } else { e };
            return json!({"ok": false, "error": error, "language": lang});
        }
    };
    if let Some(write) = batch.write_cache {
        write(mapping.clone());
    }
    json!({"ok": true, "language": lang, "map": mapping, "missing": missing, "provider": provider, "model": model})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(k: &[&str]) -> Vec<String> {
        k.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn answers_parse_like_python() {
        let k = keys(&["Save", "Open", "Close"]);
        let (map, missing) = parse_batch_response("```json\n{\"Save\": \"Speichern\", \"1\": \"Öffnen\", \"Close\": \" \"}\n```", &k).unwrap();
        assert_eq!(Value::Object(map), json!({"Save": "Speichern", "Open": "Öffnen"}));
        assert_eq!(missing, ["Close"]);
        assert_eq!(parse_batch_response("[1]", &k).unwrap_err(), "Translation response must be a JSON object");
        assert_eq!(parse_batch_response("{}", &k).unwrap_err(), "No translations in model response");
        assert_eq!(parse_batch_response("{\"Save\": \"S\"}", &k).unwrap_err(), "Model missed too many keys (2/3)");
    }

    #[test]
    fn batches_and_prompts_are_pythons() {
        assert_eq!(normalize_strings(&json!("{\" Hi \": \"\", \"\": \"x\", \"Hi\": 1}")).unwrap(), ["Hi"]);
        assert_eq!(normalize_strings(&json!({})).unwrap_err(), "strings is empty");
        let big: Map<String, Value> = (0..41).map(|i| (format!("k{i}"), json!(""))).collect();
        assert!(normalize_strings(&Value::Object(big)).unwrap_err().starts_with("Batch too large (max 40)"));
        assert_eq!(
            user_prompt("de", &keys(&["Save", "Öffnen"])),
            "Target language: de\nBatch size: 2\nCategory hint: UI chrome labels\n\n\
             Return ONLY JSON with the SAME keys; translate each value:\n{\"Save\": \"Save\", \"Öffnen\": \"Öffnen\"}"
        );
        let map = json!({"Save": "Speichern"});
        assert_eq!(merge_cache(Some(json!({"Open": "Öffnen", "Save": "old"})), map.as_object().unwrap()), json!({"Open": "Öffnen", "Save": "Speichern"}));
        assert_eq!(merge_cache(Some(json!([1])), map.as_object().unwrap()), map);
    }
}
