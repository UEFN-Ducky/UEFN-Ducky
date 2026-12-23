//! Model windows and prices (`backend/agent/model_pricing.py`, `model_fetch.get_model_info`,
//! `context_tokens.context_limit_for_model`), from the models the gateways last listed
//! (`cache_docs` / `models_cache`: `{provider: [ModelInfo row, ...]}`).
//!
//! ponytail: the gateways' own registrations (`cost_mode`, model ids they claim, plugin
//! provider ids) live in the plugin sidecar; until it answers them they come in as
//! `Gateways`, empty by default. Models fetched since the cache doc was last written are
//! not seen here.

use std::collections::{BTreeSet, HashMap};

use serde_json::Value;

use crate::api::Api;
use crate::store::kv;
use crate::store::pyjson::{int, pystr, truthy};

/// What the plugin gateways registered (`plugin_host/gateways.py`).
#[derive(Default, Clone)]
pub struct Gateways {
    /// provider id → its `cost_mode` ("inclusive_input" bills cache reads on top of input).
    pub cost_modes: HashMap<String, String>,
    /// lowercase model id or alias → the gateway that owns it (`provider_for_model`).
    pub model_owners: HashMap<String, String>,
    /// `registered_providers()`.
    pub providers: Vec<String>,
}

/// `_CAPABILITY_CACHE`: `(provider, model id)` → its ModelInfo row.
#[derive(Default, Clone)]
pub struct Models(HashMap<(String, String), Value>);

/// Ollama's own default window: many local models hold 8k to 32k, so an unknown one is
/// assumed small; assuming large let the first message overflow it.
pub const OLLAMA_UNKNOWN_WINDOW: i64 = 8_192;

const KNOWN: [&str; 7] = ["anthropic", "openai", "gemini", "ollama", "cursor", "kimi", "spacexai"];
const PREFERRED: [&str; 7] = ["ollama", "anthropic", "openai", "gemini", "kimi", "spacexai", "cursor"];

fn text(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

fn price(row: &Value, name: &str) -> Option<f64> {
    row.get(name).and_then(Value::as_f64)
}

impl Models {
    /// `_seed_models_from_cache`: every row with an id, under its lowercased provider.
    pub fn from_doc(doc: &Value) -> Self {
        let mut rows = HashMap::new();
        for (provider, list) in doc.as_object().into_iter().flatten() {
            for row in list.as_array().into_iter().flatten().filter(|row| row.is_object()) {
                if let Some(id) = row.get("id").and_then(Value::as_str) {
                    rows.insert((provider.trim().to_lowercase(), id.to_string()), row.clone());
                }
            }
        }
        Models(rows)
    }

    pub async fn load(api: &Api) -> Self {
        let Ok(store) = api.repos.store().await else { return Self::default() };
        kv::get_doc(store, "cache_docs", "models_cache".into()).await.ok().flatten().map(|doc| Self::from_doc(&doc)).unwrap_or_default()
    }

    /// `get_model_info`.
    pub fn info(&self, provider: &str, model: &str) -> Option<&Value> {
        let (provider, model) = (provider.trim().to_lowercase(), model.trim().to_string());
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        self.0.get(&(provider, model))
    }

    /// `context_limit_for_model`: the listed window (a local model's `context_limit`, as
    /// its plugin reports it), None when unknown; an Ollama model not listed with one is
    /// [`OLLAMA_UNKNOWN_WINDOW`]. An empty provider is Settings → agent_provider
    /// (`default_provider`).
    pub fn context_limit(&self, model: &str, provider: &str, default_provider: &str) -> Option<i64> {
        let provider = if provider.trim().is_empty() { default_provider } else { provider };
        let listed = self.info(provider, model).map(|row| int(&row["context_limit"])).filter(|n| *n > 0);
        let local = provider.trim().eq_ignore_ascii_case("ollama") && !model.trim().is_empty();
        listed.or(local.then_some(OLLAMA_UNKNOWN_WINDOW))
    }

    /// `price_for_model`: (input, cached input, output, cache write) per 1M tokens.
    pub fn prices(&self, model: &str, provider: &str) -> Option<(f64, f64, f64, f64)> {
        let row = self.info(provider, model)?;
        let (input, output) = (price(row, "price_in")?, price(row, "price_out")?);
        Some((input, price(row, "price_cached_in").unwrap_or(input), output, price(row, "price_cache_write").unwrap_or(0.0)))
    }

    /// `infer_provider`: the gateway a model id most likely belongs to.
    pub fn infer_provider(&self, model: &str, gateways: &Gateways) -> String {
        let raw = model.trim();
        if raw.is_empty() {
            return String::new();
        }
        let m = raw.to_lowercase();
        let bare = m.rsplit(':').next().unwrap_or(&m);
        if let Some(owner) = gateways.model_owners.get(bare).filter(|o| !o.is_empty()) {
            return owner.clone();
        }
        if let Some((prefix, _)) = raw.split_once(':') {
            let prefix = prefix.trim().to_lowercase();
            if KNOWN.contains(&prefix.as_str()) || gateways.providers.contains(&prefix) {
                return prefix;
            }
        }
        let hits: BTreeSet<&str> = self.0.keys().filter(|(_, id)| id == raw || id.to_lowercase() == m).map(|(p, _)| p.as_str()).collect();
        if hits.len() == 1 {
            return hits.first().map(|p| p.to_string()).unwrap_or_default();
        }
        if let Some(first) = hits.first() {
            return PREFERRED.into_iter().find(|p| hits.contains(p)).unwrap_or(*first).to_string();
        }
        let guess = if m.contains("claude") {
            "anthropic"
        } else if m.contains("gemini") {
            "gemini"
        } else if m.starts_with("grok") {
            "spacexai"
        } else if m.starts_with("kimi") || m.starts_with("moonshot") {
            "kimi"
        } else if raw.contains(':') && !m.starts_with("ft:") {
            "ollama"
        } else {
            "openai"
        };
        guess.to_string()
    }

    /// `resolve_provider_for_model`: the recorded gateway while it still lists the model.
    pub fn resolve_provider(&self, model: &str, recorded: &str, gateways: &Gateways) -> String {
        let (model, recorded) = (model.trim(), recorded.trim().to_lowercase());
        if model.is_empty() {
            return recorded;
        }
        let inferred = self.infer_provider(model, gateways);
        if recorded.is_empty() || recorded == inferred {
            return if recorded.is_empty() { inferred } else { recorded };
        }
        if self.info(&recorded, model).is_some() {
            return recorded;
        }
        if !inferred.is_empty() && self.info(&inferred, model).is_some() {
            return inferred;
        }
        if inferred == "ollama" && ["openai", "anthropic", "gemini", "kimi", "spacexai", "cursor"].contains(&recorded.as_str()) {
            return inferred;
        }
        recorded
    }

    /// `estimate_cost_usd`: None when the model has no listed price.
    pub fn estimate_cost(&self, provider: &str, model: &str, tokens: [i64; 4], gateways: &Gateways) -> Option<f64> {
        let (in_p, cached_p, out_p, write_p) = self.prices(model, provider)?;
        let [inp, out, cread, cwrite] = tokens.map(|n| n.max(0) as f64);
        let inclusive = gateways.cost_modes.get(provider).is_some_and(|mode| mode.trim().eq_ignore_ascii_case("inclusive_input"));
        let cost = if inclusive {
            inp * in_p + cread * cached_p + cwrite * write_p + out * out_p
        } else {
            (inp - cread).max(0.0) * in_p + cread * cached_p + out * out_p
        };
        Some(cost / 1_000_000.0)
    }

    /// `call_cost_usd`: a cost the backend reported wins; else the call's own model's price.
    pub fn call_cost(&self, call: &Value, fallback_provider: &str, fallback_model: &str, gateways: &Gateways) -> Option<f64> {
        if let Some(reported) = call.get("cost_usd").filter(|v| v.is_number()).and_then(Value::as_f64) {
            return Some(reported);
        }
        let own_model = text(&call["model"]).trim().to_string();
        let model = if own_model.is_empty() { fallback_model.to_string() } else { own_model };
        let mut provider = text(&call["provider"]).trim().to_string();
        if provider.is_empty() {
            provider = self.infer_provider(&model, gateways);
        }
        if provider.is_empty() {
            provider = fallback_provider.to_string();
        }
        let n = |name: &str| int(&call[name]);
        self.estimate_cost(&provider, &model, [n("input_tokens"), n("output_tokens"), n("cache_read_tokens"), n("cache_write_tokens")], gateways)
    }

    /// `usage_cost_report`: the priced calls' sum, None when none has a price.
    pub fn usage_cost(&self, provider: &str, model: &str, calls: &[Value], gateways: &Gateways) -> Option<f64> {
        let known: Vec<f64> = calls.iter().filter_map(|call| self.call_cost(call, provider, model, gateways)).collect();
        (!known.is_empty()).then(|| known.iter().sum())
    }
}

/// `token_high_water`: the setting, capped at 65% of a known window (at least 1000).
pub fn high_water(setting: i64, limit: Option<i64>) -> i64 {
    match limit.filter(|n| *n > 0) {
        Some(limit) => setting.min(((limit as f64 * 0.65) as i64).max(1000)),
        None => setting,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn models() -> Models {
        Models::from_doc(&json!({
            "Anthropic": [{"id": "claude-x", "context_limit": 200000, "price_in": 3.0, "price_out": 15.0, "price_cached_in": 0.3, "price_cache_write": 3.75}],
            "ollama": [{"id": "qwen3:latest", "context_limit": 32768}],
            "openai": [{"id": "gpt-5", "context_limit": 400000, "price_in": 1.25, "price_out": 10.0}],
        }))
    }

    #[test]
    fn windows_and_providers_come_from_the_listed_models() {
        let m = models();
        assert_eq!(m.context_limit("claude-x", "", "anthropic"), Some(200000));
        assert_eq!(m.context_limit("claude-x", "openai", "anthropic"), None);
        let gw = Gateways::default();
        assert_eq!(m.infer_provider("qwen3:latest", &gw), "ollama");
        assert_eq!(m.infer_provider("ollama:qwen3.6:latest", &gw), "ollama");
        assert_eq!(m.infer_provider("my-claude", &gw), "anthropic");
        assert_eq!(m.infer_provider("mystery", &gw), "openai");
        assert_eq!(m.resolve_provider("qwen3:latest", "openai", &gw), "ollama");
        assert_eq!(m.resolve_provider("gpt-5", "", &gw), "openai");
        assert_eq!(high_water(80_000, Some(32768)), 21299);
        assert_eq!(high_water(80_000, None), 80_000);
    }

    #[test]
    fn an_unknown_local_model_is_assumed_small_and_a_reported_size_wins() {
        let m = models();
        let unknown = m.context_limit("mystery:7b", "ollama", "");
        assert_eq!(unknown, Some(OLLAMA_UNKNOWN_WINDOW));
        assert_eq!(high_water(80_000, unknown), 5324, "65% of 8,192");
        assert_eq!(m.context_limit("mystery:7b", "", "Ollama"), Some(8192), "the default gateway counts too");
        assert_eq!(m.context_limit("qwen3:latest", "ollama", ""), Some(32768), "the size the plugin listed");
        let zero = Models::from_doc(&json!({"ollama": [{"id": "tiny", "context_limit": 0}]}));
        assert_eq!(zero.context_limit("tiny", "ollama", ""), Some(8192), "a size of 0 is no size");
        assert_eq!(m.context_limit("mystery", "openai", ""), None, "an unknown cloud model stays unknown");
        assert_eq!(high_water(80_000, m.context_limit("mystery", "openai", "")), 80_000);
        assert_eq!(m.context_limit("", "ollama", ""), None, "no model, no window");
    }

    #[test]
    fn calls_are_priced_by_their_own_model() {
        let m = models();
        let mut gw = Gateways::default();
        let call = json!({"model": "gpt-5", "provider": "openai", "input_tokens": 1000, "output_tokens": 100, "cache_read_tokens": 400});
        let cost = m.call_cost(&call, "", "", &gw).unwrap();
        assert!((cost - (600.0 * 1.25 + 400.0 * 1.25 + 100.0 * 10.0) / 1e6).abs() < 1e-12);
        gw.cost_modes.insert("anthropic".into(), "inclusive_input".into());
        let claude = json!({"model": "claude-x", "input_tokens": 1000, "cache_read_tokens": 400, "cache_write_tokens": 10});
        let cost = m.call_cost(&claude, "", "", &gw).unwrap();
        assert!((cost - (1000.0 * 3.0 + 400.0 * 0.3 + 10.0 * 3.75) / 1e6).abs() < 1e-12);
        assert_eq!(m.call_cost(&json!({"cost_usd": 0.5}), "", "", &gw), Some(0.5));
        assert_eq!(m.usage_cost("", "", &[json!({"model": "unknown"})], &gw), None);
    }
}
