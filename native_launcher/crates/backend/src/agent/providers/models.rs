//! The model a new chat or Ducky runs on (`frontend/favorite_models.py`:
//! `resolve_model_strict`, `allow_create_without_model`, `chat_model_choice`).
//!
//! A profile's own model always wins; without one, Settings → LLMs → Default Model applies.
//! A missing or unavailable pick is refused, never quietly swapped for another model.
//!
//! What is installed and offered comes in as a [`Catalog`]: the coding agents and gateways
//! are Store plugins, and the plugin host knows them (detect results, cached model lists,
//! `normalize_model`, `fallback_model`). Resolving is plain work on it, so it never waits on
//! a provider or a CLI.

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::store::pyjson::{pystr, repr, truthy};

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct AgentModels {
    pub models: BTreeSet<String>,
    /// `false`: the agent says it is signed out; `None`: it did not say.
    pub logged_in: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Fallback {
    pub provider: String,
    /// The gateway's `fallback_model` option.
    pub model: String,
    pub visible: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Catalog {
    /// Every contributed coding agent (`coding_agent_backends`).
    pub coding_agents: BTreeSet<String>,
    /// Every contributed or registered gateway (`api_backends`).
    pub api_backends: BTreeSet<String>,
    /// Installed, enabled and available coding agents, with their live models.
    pub agents: BTreeMap<String, AgentModels>,
    /// The cached model lists per gateway; a gateway not here is not known yet.
    pub api_models: BTreeMap<String, BTreeSet<String>>,
    /// A coding agent's `normalize_model`, as the names it maps (`default` → `auto`).
    pub aliases: BTreeMap<String, BTreeMap<String, String>>,
    /// Gateways with a `fallback_model`, in registration order.
    pub fallbacks: Vec<Fallback>,
}

/// The plugin hosts' `model_catalog` answers (`{"catalog": {...}}` each) as one catalog
/// object: lists joined, maps keyed by the first host that names a key.
pub fn merged_catalog(answers: Vec<Result<Value, String>>) -> Value {
    let mut out = serde_json::Map::new();
    for answer in answers.into_iter().flatten() {
        let Some(Value::Object(catalog)) = answer.get("catalog").cloned() else { continue };
        for (key, value) in catalog {
            match (out.get_mut(&key), value) {
                (Some(Value::Array(have)), Value::Array(more)) => have.extend(more),
                (Some(Value::Object(have)), Value::Object(more)) => {
                    for (k, v) in more {
                        have.entry(k).or_insert(v);
                    }
                }
                (None, value) => drop(out.insert(key, value)),
                _ => {}
            }
        }
    }
    Value::Object(out)
}

/// The catalog every plugin host knows together; empty with no host or no answer.
pub async fn live_catalog<T: serde::de::DeserializeOwned + Default>() -> T {
    let Some(pool) = crate::plugins::pool() else { return T::default() };
    let answers = pool.broadcast("model_catalog", json!({}), std::time::Duration::from_secs(5)).await;
    serde_json::from_value(merged_catalog(answers)).unwrap_or_default()
}

impl Catalog {
    fn is_agent(&self, backend: &str) -> bool {
        self.coding_agents.contains(backend)
    }

    fn agent_models(&self, signed_in_only: bool) -> impl Iterator<Item = (&String, &AgentModels)> {
        self.agents.iter().filter(move |(id, info)| self.is_agent(id) && !(signed_in_only && info.logged_in == Some(false)))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub coding_agent: String,
    pub model: String,
    pub provider: String,
    /// `backend:model`.
    pub selection: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub message: String,
    pub requested: String,
    /// The failing pick is the Default Model, not the profile's own.
    pub from_default: bool,
}

pub type Resolved = Result<Choice, Refusal>;

pub fn to_json(resolved: &Resolved) -> Value {
    match resolved {
        Ok(c) => json!({"ok": true, "coding_agent": c.coding_agent, "model": c.model, "provider": c.provider, "selection": c.selection}),
        Err(r) => json!({"ok": false, "code": r.code, "message": r.message, "requested": r.requested, "from_default": r.from_default}),
    }
}

fn choice(catalog: &Catalog, backend: &str, model: &str) -> Choice {
    let agent = catalog.is_agent(backend);
    Choice {
        coding_agent: if agent { backend.to_string() } else { "ducky".to_string() },
        model: model.to_string(),
        provider: if agent { String::new() } else { backend.to_string() },
        selection: format!("{backend}:{model}"),
    }
}

fn refuse(code: &'static str, message: String, requested: &str) -> Refusal {
    Refusal { code, message, requested: requested.to_string(), from_default: false }
}

fn backend_key(raw: &str) -> String {
    raw.trim().to_lowercase().replace('-', "_")
}

/// `backend:model` when both are there and the backend is known (`parse_selection`).
fn parse_selection(catalog: &Catalog, raw: &str) -> Option<(String, String)> {
    let (backend, model) = raw.trim().split_once(':')?;
    let (backend, mut model) = (backend_key(backend), model.trim().to_string());
    if backend.is_empty() || model.is_empty() || !(catalog.is_agent(&backend) || catalog.api_backends.contains(&backend)) {
        return None;
    }
    if let Some(to) = catalog.aliases.get(&backend).and_then(|names| names.get(&model)) {
        let to = to.trim();
        if !to.is_empty() {
            model = to.to_string();
        }
    }
    (model.to_lowercase() != "default").then_some((backend, model))
}

/// The profile's first non-empty pick (`first_favorite`).
pub fn first_favorite(raw: &Value) -> String {
    let items = raw.as_array().map(Vec::as_slice).unwrap_or_default();
    items.iter().filter(|item| truthy(item)).map(|item| pystr(item).trim().to_string()).find(|text| !text.is_empty()).unwrap_or_default()
}

/// The model for a Ducky or chat; `favorite_models` is the profile's list (or nothing).
pub fn resolve_model_strict(catalog: &Catalog, favorite_models: &Value, default_model: &str) -> Resolved {
    let resolved = resolve(catalog, favorite_models, default_model);
    match resolved {
        Err(refusal) if first_favorite(favorite_models).is_empty() => Err(Refusal { from_default: true, ..refusal }),
        other => other,
    }
}

fn resolve(catalog: &Catalog, favorite_models: &Value, default_model: &str) -> Resolved {
    let mut requested = first_favorite(favorite_models);
    let mut place = "in the Ducky profile";
    if requested.is_empty() {
        requested = default_model.trim().to_string();
        place = "in Settings → LLMs → Default Model";
    }
    if requested.is_empty() {
        let message = "No model selected. Pick a model on this Ducky, or set a Default Model in Settings → LLMs so every Ducky without one uses it.";
        return Err(refuse("model_required", message.to_string(), ""));
    }
    if catalog.is_agent(&backend_key(&requested)) {
        let message = format!("Saved choice {} is an agent name, not an exact model. Re-pick a concrete model (e.g. Cursor → composer-2.5) {place}.", repr(&json!(requested)));
        return Err(refuse("model_needs_repick", message, &requested));
    }
    let bare = requested.trim().to_string();
    let selection = parse_selection(catalog, &requested)
        // A bare id a signed-in coding agent offers runs there, on its subscription.
        .or_else(|| catalog.agent_models(true).find(|(_, info)| info.models.contains(&bare)).map(|(id, _)| (id.clone(), bare.clone())))
        // A bare API model id only when exactly one gateway's list has it.
        .or_else(|| {
            let mut matches = catalog.api_models.iter().filter(|(_, ids)| ids.contains(&bare));
            match (matches.next(), matches.next()) {
                (Some((provider, _)), None) => Some((provider.clone(), bare.clone())),
                _ => None,
            }
        });
    let Some((backend, model)) = selection else {
        let message = format!("Saved model {} is missing or ambiguous. Re-pick an exact model {place}.", repr(&json!(bare)));
        return Err(refuse("model_unavailable", message, &requested));
    };
    let qualified = format!("{backend}:{model}");
    if catalog.is_agent(&backend) {
        let Some(info) = catalog.agent_models(false).find(|(id, _)| **id == backend).map(|(_, info)| info) else {
            let message = format!("Coding agent {} is unavailable. Enable it in Settings → LLMs → Coding Agents, or re-pick the model {place}.", repr(&json!(backend)));
            return Err(refuse("model_unavailable", message, &qualified));
        };
        if !info.models.contains(&model) {
            let message = format!("Model {} is not advertised by {backend}. Re-pick a model from the live list {place}.", repr(&json!(model)));
            return Err(refuse("model_unavailable", message, &qualified));
        }
        return Ok(choice(catalog, &backend, &model));
    }
    if catalog.api_models.get(&backend).is_some_and(|ids| !ids.contains(&model)) {
        let message = format!("Model {} is not available from {backend}. Re-pick a model from the live list {place}.", repr(&json!(model)));
        return Err(refuse("model_unavailable", message, &qualified));
    }
    Ok(choice(catalog, &backend, &model))
}

/// Making a chat may go on with no model: none set, or a Default Model no longer offered.
/// A bad explicit pick is still refused.
pub fn allow_create_without_model(resolved: Resolved) -> Resolved {
    match resolved {
        Err(refusal) if refusal.code == "model_required" || refusal.from_default => {
            Ok(Choice { coding_agent: "ducky".into(), model: String::new(), provider: String::new(), selection: ":".into() })
        }
        other => other,
    }
}

/// A gateway's `fallback_model` for a chat with no usable model (`fallback_selection`).
fn fallback_selection(catalog: &Catalog) -> Option<Choice> {
    let row = catalog.fallbacks.iter().find(|f| !f.model.trim().is_empty() && catalog.api_backends.contains(&f.provider) && f.visible)?;
    let wanted = row.model.trim();
    let ids = catalog.api_models.get(&row.provider);
    let model = match ids {
        Some(ids) if !ids.is_empty() && !ids.contains(wanted) => ids.iter().next().expect("not empty").as_str(),
        _ => wanted,
    };
    Some(choice(catalog, &row.provider, model))
}

fn first_api_model(catalog: &Catalog) -> Option<Choice> {
    catalog.api_models.iter().find_map(|(provider, ids)| ids.iter().next().map(|id| choice(catalog, provider, id)))
}

/// A Default Model its coding agent no longer offers: stay on that agent with its `auto`
/// model (else the first it offers).
fn same_agent_model(catalog: &Catalog, refusal: &Refusal) -> Option<Choice> {
    let (backend, _) = parse_selection(catalog, &refusal.requested).filter(|(backend, _)| catalog.is_agent(backend))?;
    let models = &catalog.agent_models(false).find(|(id, _)| **id == backend)?.1.models;
    let model = if models.contains("auto") { "auto" } else { models.iter().next()? };
    Some(choice(catalog, &backend, model))
}

/// The model a chat with none takes: the Default Model, else a gateway's fallback model;
/// `(None, why)` when there is none and the person picks one. `keep_agent`: the chat stays
/// on Ducky's own agent, so a coding-agent Default Model does not apply.
pub fn chat_model_choice(catalog: &Catalog, default_model: &str, keep_agent: bool) -> (Option<Choice>, String) {
    let resolved = resolve_model_strict(catalog, &Value::Null, default_model);
    if let Ok(found) = &resolved {
        if !found.model.is_empty() && !(keep_agent && found.coding_agent != "ducky") {
            return (Some(found.clone()), String::new());
        }
    }
    let same_agent = match &resolved {
        Err(refusal) if !keep_agent => same_agent_model(catalog, refusal),
        _ => None,
    };
    if let Some(found) = same_agent {
        return (Some(found), String::new());
    }
    let fallback = fallback_selection(catalog).or_else(|| if keep_agent { first_api_model(catalog) } else { None });
    if let Some(found) = fallback {
        return (Some(found), String::new());
    }
    let why = match &resolved {
        Ok(_) => "This ducky has no model".to_string(),
        Err(refusal) if refusal.code == "model_required" => "No Default Model is set".to_string(),
        Err(refusal) => {
            let named = if refusal.requested.is_empty() { default_model.trim() } else { refusal.requested.as_str() };
            format!("Your Default Model {named} isn't available")
        }
    };
    (None, format!("{why}. Pick a model below and this ducky uses it."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        serde_json::from_value(json!({
            "coding_agents": ["claude_code", "cursor", "codex"],
            "api_backends": ["openai", "anthropic"],
            "agents": {"claude_code": {"models": ["claude-opus-5-5", "auto"]}, "codex": {"models": ["gpt-6.1-sol"], "logged_in": false}},
            "api_models": {"openai": ["gpt-6.1-sol", "gpt-6-mini"], "anthropic": ["claude-opus-5-5"]},
            "aliases": {"claude_code": {"default": "auto"}},
            "fallbacks": [{"provider": "openai", "model": "gpt-6-mini", "visible": true}],
        }))
        .unwrap()
    }

    #[test]
    fn a_profiles_model_wins_and_the_default_fills_in() {
        let c = catalog();
        let mine = resolve_model_strict(&c, &json!(["", "claude-code:claude-opus-5-5"]), "openai:gpt-6-mini").unwrap();
        assert_eq!((mine.coding_agent.as_str(), mine.provider.as_str(), mine.model.as_str()), ("claude_code", "", "claude-opus-5-5"));
        let blank = resolve_model_strict(&c, &json!([]), " openai:gpt-6-mini ").unwrap();
        assert_eq!((blank.coding_agent.as_str(), blank.provider.as_str(), blank.selection.as_str()), ("ducky", "openai", "openai:gpt-6-mini"));
        // `default` maps to the agent's own name for it.
        assert_eq!(resolve_model_strict(&c, &json!(["claude_code:default"]), "").unwrap().model, "auto");
    }

    #[test]
    fn every_hosts_answer_counts() {
        // The shared host knows the gateways, an isolated one Claude Code; a failed host adds nothing.
        let shared = json!({"catalog": {"coding_agents": ["codex"], "api_backends": ["openai"], "agents": {"codex": {"models": ["gpt"]}}, "billing": {"openai": "api_key"}}});
        let own = json!({"catalog": {"coding_agents": ["claude_code"], "agents": {"claude_code": {"models": ["claude-opus-5-5"]}}}});
        let c: Catalog = serde_json::from_value(merged_catalog(vec![Ok(shared), Err("down".into()), Ok(own), Ok(json!({}))])).unwrap();
        let mine = resolve_model_strict(&c, &json!(["claude-code:claude-opus-5-5"]), "").unwrap();
        assert_eq!((mine.coding_agent.as_str(), mine.model.as_str()), ("claude_code", "claude-opus-5-5"));
        assert!(c.is_agent("codex") && c.api_backends.contains("openai"));
        assert_eq!(serde_json::from_value::<Catalog>(merged_catalog(vec![])).unwrap().coding_agents.len(), 0);
    }

    #[test]
    fn a_bad_pick_is_refused_with_pythons_words() {
        let c = catalog();
        let refused = resolve_model_strict(&c, &json!(["openai:gpt-1"]), "").unwrap_err();
        assert_eq!(refused.message, "Model 'gpt-1' is not available from openai. Re-pick a model from the live list in the Ducky profile.");
        assert!(!refused.from_default);
        let agent = resolve_model_strict(&c, &json!(["cursor"]), "").unwrap_err();
        assert_eq!(agent.code, "model_needs_repick");
        let gone = resolve_model_strict(&c, &Value::Null, "cursor:composer-2.5").unwrap_err();
        assert!(gone.from_default && gone.message.starts_with("Coding agent 'cursor' is unavailable."));
        // A bare id: the signed-in agent's would win, but Codex is signed out; two gateways? no, one.
        assert_eq!(resolve_model_strict(&c, &json!(["gpt-6.1-sol"]), "").unwrap().provider, "openai");
        assert_eq!(resolve_model_strict(&c, &json!(["claude-opus-5-5"]), "").unwrap().coding_agent, "claude_code");
        assert_eq!(resolve_model_strict(&c, &Value::Null, "").unwrap_err().code, "model_required");
        assert!(allow_create_without_model(resolve_model_strict(&c, &Value::Null, "")).unwrap().model.is_empty());
        assert!(allow_create_without_model(resolve_model_strict(&c, &json!(["openai:gpt-1"]), "")).is_err());
    }

    #[test]
    fn a_chat_with_no_model_takes_the_next_best() {
        let c = catalog();
        let (same, _) = chat_model_choice(&c, "claude_code:claude-old", false);
        assert_eq!(same.unwrap().selection, "claude_code:auto");
        let (fallback, _) = chat_model_choice(&c, "", false);
        assert_eq!(fallback.unwrap().selection, "openai:gpt-6-mini");
        let none = Catalog { fallbacks: vec![], ..catalog() };
        let (nothing, why) = chat_model_choice(&none, "", false);
        assert_eq!((nothing, why.as_str()), (None, "No Default Model is set. Pick a model below and this ducky uses it."));
        let (first, _) = chat_model_choice(&none, "claude_code:claude-opus-5-5", true);
        assert_eq!(first.unwrap().selection, "anthropic:claude-opus-5-5");
    }
}
