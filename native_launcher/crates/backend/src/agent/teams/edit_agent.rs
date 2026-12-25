//! `ducky_edit_agent`: what an agent that is already there runs on, changed from outside: its
//! AI model, thinking level, context limit, ducky profile and account, for one chat or a whole
//! team.
//!
//! Everything asked is checked for every chat before anything is saved, so a refused field
//! changes nothing. The save is [`seats::put_settings`], stamped like the model picker's: the
//! chat's next turn runs on it. A model billed per use stays shut until the person opened its
//! key to agents.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Value};

use super::tools::{app, caller, field, parse_tokens, resolve_ducky_profile, trimmed, Out};
use super::{seat_accounts, seats, Fields};
use crate::agent::plans::team::chat;
use crate::agent::providers::models::Choice;
use crate::agent::turn::extras::{ensure_thinking_menu, normalize_thinking_effort};
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::store::pyjson::{float, pystr, repr};

/// Below this a chat would start a fresh session on every turn: "200" was meant as "200k".
const LEAST_LIMIT: i64 = 10_000;
const NEXT_MESSAGE: &str = "Each chat uses this from its next message; a turn that runs now ends on what it started with.";

fn rows(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

/// A name as the lists key it.
fn key(value: &Value) -> String {
    pystr(value).trim().to_lowercase().replace('-', "_")
}

/// What a chat runs on: its coding agent ("ducky" = a gateway's own API), gateway and model.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RunsOn {
    pub(crate) agent: String,
    pub(crate) gateway: String,
    pub(crate) model: String,
}

impl RunsOn {
    pub(crate) fn chat(conv: &Value) -> Self {
        let agent = Some(field(conv, "coding_agent")).filter(|a| !a.is_empty()).unwrap_or_else(|| "ducky".into());
        Self { agent, gateway: field(conv, "provider"), model: field(conv, "model") }
    }

    pub(crate) fn picked(choice: &Choice) -> Self {
        Self { agent: choice.coding_agent.clone(), gateway: choice.provider.clone(), model: choice.model.clone() }
    }

    /// The name that picks it again: "claude_code:claude-opus-5-5", "openai:gpt-6-mini".
    pub(crate) fn name(&self) -> String {
        let on = if self.agent == "ducky" { &self.gateway } else { &self.agent };
        if on.is_empty() || self.model.is_empty() { self.model.clone() } else { format!("{on}:{}", self.model) }
    }
}

fn model_matches(row: &Value, wanted: &str) -> bool {
    let wanted = wanted.trim();
    if wanted.is_empty() {
        return false;
    }
    if pystr(&row["id"]).trim().eq_ignore_ascii_case(wanted) {
        return true;
    }
    rows(&row["aliases"]).any(|alias| pystr(alias).trim().eq_ignore_ascii_case(wanted))
}

/// The model picker's own lists: the coding agents with their models, and the gateways' models.
#[derive(Default)]
pub(crate) struct Menus {
    agents: Value,
    models: Value,
}

impl Menus {
    /// Merge `list_coding_agents` and `get_models_catalog` answers from every plugin host
    /// (shared + isolated coding-agent/gateway hosts).
    fn from_answers(agent_answers: Vec<Result<Value, String>>, model_answers: Vec<Result<Value, String>>) -> Self {
        let mut agents: Vec<Value> = Vec::new();
        for answer in agent_answers.into_iter().flatten() {
            for row in rows(&answer["agents"]) {
                let id = key(&row["id"]);
                if !id.is_empty() {
                    if let Some(existing) = agents.iter_mut().find(|a| key(&a["id"]) == id) {
                        if let Some(more) = row["models"].as_array().filter(|m| !m.is_empty()) {
                            let mut combined = existing["models"].as_array().cloned().unwrap_or_default();
                            combined.extend(more.iter().cloned());
                            existing["models"] = Value::Array(combined);
                        }
                        continue;
                    }
                }
                agents.push(row.clone());
            }
        }
        let mut models: Vec<Value> = Vec::new();
        for answer in model_answers.into_iter().flatten() {
            models.extend(rows(&answer["models"]).cloned());
        }
        Self { agents: Value::Array(agents), models: Value::Array(models) }
    }

    pub(crate) async fn read(_api: &Api) -> Self {
        let Some(pool) = crate::plugins::pool() else { return Self::default() };
        let limit = std::time::Duration::from_secs(10);
        let ask = |method: &'static str| pool.broadcast("panel_method", json!({"method": method, "args": {}}), limit);
        let (agents, models) = tokio::join!(ask("list_coding_agents"), ask("get_models_catalog"));
        Self::from_answers(agents, models)
    }

    /// The thinking levels the picker offers for a model, "off" first; None while neither list
    /// names it (still loading, or no plugin host), so nothing can be said against a level.
    pub(crate) fn levels(&self, on: &RunsOn) -> Option<Vec<String>> {
        let matching = |models: &Value, gateway: &str| -> Vec<Value> {
            rows(models)
                .filter(|m| model_matches(m, &on.model) && (gateway.is_empty() || key(&m["provider_key"]) == key(&json!(gateway))))
                .cloned()
                .collect()
        };
        let mut found: Vec<Value> = if on.agent != "ducky" {
            rows(&self.agents)
                .filter(|a| key(&a["id"]) == key(&json!(on.agent)))
                .flat_map(|a| matching(&a["models"], ""))
                .collect()
        } else {
            Vec::new()
        };
        // An agent's model with no menu of its own shows the same model's gateway row.
        found.extend(matching(&self.models, if on.agent == "ducky" { &on.gateway } else { "" }));
        if found.is_empty() {
            return None;
        }
        let menu = found.iter().find_map(|row| ensure_thinking_menu(&row["thinking_menu"]));
        Some(menu.map_or_else(|| vec!["off".to_string()], |menu| rows(&menu["levels"]).map(|level| pystr(&level["id"])).collect()))
    }
}

/// The thinking level a chat gets: the one asked for, if its model has it; with a new model
/// alone, "off" when that one hasn't the chat's level (as the picker does). None = unchanged.
pub(crate) fn level(known: Option<&[String]>, asked: &str, now: &str, new_model: bool) -> Result<Option<String>, String> {
    let has = |level: &str| known.is_none_or(|known| known.iter().any(|k| k == level));
    if asked.is_empty() {
        return Ok((new_model && !has(&normalize_thinking_effort(now))).then(|| "off".to_string()));
    }
    let wanted = normalize_thinking_effort(asked);
    if has(&wanted) {
        return Ok(Some(wanted));
    }
    Err(format!("has no thinking level {}. It has: {}.", repr(&json!(asked)), known.unwrap_or_default().join(", ")))
}

/// Validate a requested thinking / effort level for a newly picked model.
/// Returns `Ok(None)` when `asked` is blank, `Ok(Some(normalized))` when valid, or an error
/// naming the model and its supported levels when invalid.
pub(crate) async fn resolve_thinking(api: &Api, choice: &Choice, asked: &str) -> Result<Option<String>, String> {
    let asked = asked.trim();
    if asked.is_empty() {
        return Ok(None);
    }
    let on = RunsOn::picked(choice);
    if on.model.is_empty() {
        return Err("Cannot set thinking without a model: pass model too.".into());
    }
    let menus = Menus::read(api).await;
    level(menus.levels(&on).as_deref(), asked, "", false).map_err(|why| format!("{} {why}", on.name()))
}

/// "200k" as tokens; "default" (or "0") = 0, the usual limit again; None = not asked.
fn limit(asked: &str) -> Result<Option<i64>, String> {
    if asked.is_empty() {
        return Ok(None);
    }
    if asked == "0" || asked.eq_ignore_ascii_case("default") {
        return Ok(Some(0));
    }
    match parse_tokens(asked) {
        tokens if tokens >= LEAST_LIMIT => Ok(Some(tokens)),
        _ => Err(format!("context_limit is in tokens, at least 10k, such as \"200k\" (\"default\" = the usual limit), not {}.", repr(&json!(asked)))),
    }
}

/// The agent list's `model` (the name that picks it again) and `thinking`, where they are set.
pub(super) fn describe(conv: &Value, row: &mut Fields) {
    let model = RunsOn::chat(conv).name();
    if !model.is_empty() {
        row.insert("model".into(), json!(model));
    }
    let thinking = normalize_thinking_effort(&field(conv, "thinking_effort"));
    if thinking != "off" {
        row.insert("thinking".into(), json!(thinking));
    }
}

/// `ducky_edit_agent`: one chat (default: the caller) or everyone in a group.
pub(super) async fn edit_agent(args: &Value, who: &Value) -> Out {
    edit(&app()?, args, who).await
}

async fn edit(api: &Arc<Api>, args: &Value, who: &Value) -> Out {
    let [model, ducky, account] = ["model", "ducky", "account"].map(|name| trimmed(args, name));
    let thinking = {
        let t = trimmed(args, "thinking");
        if t.is_empty() { trimmed(args, "effort") } else { t }
    };
    let limit = limit(&trimmed(args, "context_limit"))?;
    if [&model, &thinking, &ducky, &account].iter().all(|asked| asked.is_empty()) && limit.is_none() {
        return Err("Nothing to change: pass model, thinking, context_limit, ducky or account.".into());
    }
    let chats = seat_accounts::targets(api, args, who).await?;
    if chats.is_empty() {
        return Err("This group has no chats in it.".into());
    }
    if !ducky.is_empty() && chats.len() > 1 {
        return Err("ducky changes one chat at a time: pass its conv_id.".into());
    }
    let profile = resolve_ducky_profile(api, &ducky).await?;
    if profile.is_none() && !ducky.is_empty() {
        return Err(format!("No ducky named {}. Call ducky_list_duckies to see available duckies.", repr(&json!(ducky))));
    }
    let choice = if model.is_empty() {
        None
    } else {
        let me = caller(who);
        let lead = if me.is_empty() { None } else { chat(api, &me).await };
        Some(seats::model_for_agent(api, &model, lead.as_ref()).await?)
    };
    let menus = if choice.is_some() || !thinking.is_empty() { Menus::read(api).await } else { Menus::default() };
    let (mut edits, mut backends) = (Vec::new(), BTreeSet::new());
    for conv in &chats {
        let on = choice.as_ref().map_or_else(|| RunsOn::chat(conv), RunsOn::picked);
        if on.model.is_empty() && !thinking.is_empty() {
            return Err(format!("{} has no model yet: pass its model too.", repr(&conv["title"])));
        }
        let mut set = Fields::new();
        let level = level(menus.levels(&on).as_deref(), &thinking, &field(conv, "thinking_effort"), choice.is_some());
        if let Some(level) = level.map_err(|why| format!("{} of {} {why} Nothing was changed.", on.name(), repr(&conv["title"])))? {
            set.insert("thinking_effort".into(), json!(level));
        }
        if let Some(limit) = limit {
            set.insert("context_limit_tokens".into(), json!(limit));
        }
        edits.push((field(conv, "id"), field(conv, "parent_conv_id"), set));
        backends.insert(seat_accounts::provider(&on.agent, &on.gateway));
    }
    if !account.is_empty() {
        // A team on two providers: each account belongs to one, so one that knows it is enough.
        let mut refusals = Vec::new();
        for backend in &backends {
            refusals.extend(seat_accounts::choose(backend, &account).await.err());
        }
        if refusals.len() == backends.len() {
            return Err(refusals.swap_remove(0));
        }
    }
    for (id, group_id, set) in edits {
        let mut row = choice.as_ref().map(seats::row_model).unwrap_or_default();
        if let Some(profile) = &profile {
            let mut config = seats::profile_fields(profile);
            if !group_id.is_empty() {
                // A seat keeps the name its team knows it by.
                config.remove("ducky_name");
            }
            row.extend(["profile_id", "ducky_style", "tts_voice", "tts_speed"].map(|name| (name.to_string(), config[name].clone())));
            take_profile(api, &id, config).await?;
        }
        seats::put_settings(api, &id, set, choice.as_ref()).await?;
        if !row.is_empty() && !group_id.is_empty() {
            seats::put_row(api, &group_id, &id, &row).await?;
        }
    }
    let moved = if account.is_empty() {
        Value::Null
    } else {
        let sent = json!({"account": account, "conv_id": trimmed(args, "conv_id"), "group_id": trimmed(args, "group_id")});
        seat_accounts::set_account(&sent, who).await?
    };
    let mut changed = Vec::new();
    for conv in &chats {
        let id = field(conv, "id");
        let account = rows(&moved["changed"]).find(|row| row["conv_id"] == id.as_str()).map(|row| &row["account"]);
        changed.push(shown(&chat(api, &id).await.unwrap_or_default(), account, RUNS.is_running(&id)));
    }
    let mut out = json!({"ok": true, "changed": changed, "note": NEXT_MESSAGE});
    if rows(&moved["not_changed"]).next().is_some() {
        out["account_not_changed"] = moved["not_changed"].clone();
    }
    Ok(out)
}

/// The panel's own `apply_ducky_config`.
async fn take_profile(api: &Arc<Api>, conv_id: &str, config: Fields) -> Result<(), String> {
    let run = crate::panel_chats::methods().get("apply_ducky_config").map(|m| m.run).ok_or("apply_ducky_config is not a Rust method")?;
    let done = run(Arc::clone(api), Fields::from_iter([("conv_id".to_string(), json!(conv_id)), ("config".into(), Value::Object(config))])).await?;
    if done["ok"] == true { Ok(()) } else { Err(field(&done, "error")) }
}

/// What a chat runs on now.
fn shown(conv: &Value, account: Option<&Value>, running: bool) -> Value {
    let mut out = Fields::from_iter([("conv_id".to_string(), conv["id"].clone()), ("title".into(), conv["title"].clone()), ("ducky".into(), json!(field(conv, "ducky_name")))]);
    describe(conv, &mut out);
    out.entry("thinking").or_insert(json!("off"));
    if let Some(limit) = float(&conv["context_limit_tokens"]).filter(|limit| *limit > 0.0) {
        out.insert("context_limit".into(), json!(limit as i64));
    }
    if let Some(account) = account {
        out.insert("account".into(), account.clone());
    }
    out.insert("working_now".into(), json!(running));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::super::tools::save_doc;
    use super::*;

    fn on(agent: &str, gateway: &str, model: &str) -> RunsOn {
        RunsOn { agent: agent.into(), gateway: gateway.into(), model: model.into() }
    }

    fn menus() -> Menus {
        Menus {
            agents: json!([{"id": "claude-code", "models": [{"id": "opus", "thinking_menu": {"levels": [{"id": "high"}, {"id": "Max"}]}}, {"id": "haiku", "thinking_menu": null}]}]),
            models: json!([
                {"id": "gpt", "provider_key": "openai", "thinking_menu": {"levels": [{"id": "low"}]}},
                {"id": "gpt", "provider_key": "other", "thinking_menu": null},
                {"id": "haiku", "provider_key": "anthropic", "thinking_menu": {"levels": [{"id": "medium"}]}},
            ]),
        }
    }

    #[test]
    fn a_models_levels_are_the_pickers() {
        let menus = menus();
        assert_eq!(menus.levels(&on("claude_code", "", "opus")).unwrap(), ["off", "high", "max"]);
        assert_eq!(menus.levels(&on("claude_code", "", "haiku")).unwrap(), ["off", "medium"], "the gateway's row stands in");
        assert_eq!(menus.levels(&on("ducky", "OpenAI", "gpt")).unwrap(), ["off", "low"]);
        assert_eq!(menus.levels(&on("ducky", "other", "gpt")).unwrap(), ["off"], "listed, without thinking");
        assert_eq!(menus.levels(&on("codex", "", "nobody-lists-it")), None);
        assert_eq!(Menus::default().levels(&on("claude_code", "", "opus")), None);
    }

    #[test]
    fn a_level_the_model_lacks_is_refused_and_an_old_one_goes_off_with_a_new_model() {
        let known = ["off".to_string(), "high".to_string()];
        assert_eq!(level(Some(&known), "HIGH", "", false), Ok(Some("high".into())));
        assert_eq!(level(Some(&known), "none", "high", false), Ok(Some("off".into())));
        assert_eq!(level(Some(&known), "max", "", true).unwrap_err(), "has no thinking level 'max'. It has: off, high.");
        assert_eq!(level(None, "max", "", true), Ok(Some("max".into())), "no list to check it against");
        assert_eq!(level(Some(&known), "", "max", true), Ok(Some("off".into())));
        assert_eq!(level(Some(&known), "", "high", true), Ok(None));
        assert_eq!(level(Some(&known), "", "max", false), Ok(None), "nothing about its model changes");
    }

    #[test]
    fn a_limit_is_tokens_or_the_usual_one() {
        assert_eq!(limit(""), Ok(None));
        assert_eq!((limit("200k"), limit("1.5m"), limit("Default"), limit("0")), (Ok(Some(200_000)), Ok(Some(1_500_000)), Ok(Some(0)), Ok(Some(0))));
        for bad in ["200", "lots", "-5k"] {
            assert!(limit(bad).unwrap_err().contains("at least 10k"), "{bad}");
        }
    }

    async fn saved(api: &Api, id: &str) -> Value {
        chat(api, id).await.unwrap()
    }

    /// A lead, and a group of two members on Codex, in a store of its own.
    async fn team(name: &str) -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-edit-agent-{name}-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let roster = json!([{"member_conv_id": "m1", "name": "Search lead", "model": "codex:gpt", "coding_agent": "codex"}, {"member_conv_id": "m2", "name": "Tests"}]);
        for doc in [
            json!({"id": "lead", "title": "Lead", "folder_id": ""}),
            json!({"id": "hub", "title": "Kit", "folder_id": "", "is_group": true, "leader_conv_id": "lead", "group_members": roster}),
            json!({"id": "m1", "title": "One", "folder_id": "", "parent_conv_id": "hub", "ducky_name": "Search lead", "coding_agent": "codex", "model": "gpt", "settings_edited": 5.0}),
            json!({"id": "m2", "title": "Two", "folder_id": "", "parent_conv_id": "hub", "ducky_name": "Tests", "coding_agent": "codex", "model": "gpt"}),
        ] {
            save_doc(&api, doc, None).await.unwrap();
        }
        (api, dir)
    }

    #[tokio::test]
    async fn a_new_model_reaches_the_chat_and_its_roster_row_and_outlives_a_running_turn() {
        let (api, dir) = team("model").await;
        let choice = Choice { coding_agent: "claude_code".into(), model: "opus".into(), provider: String::new(), selection: "claude_code:opus".into() };
        seats::put_settings(&api, "m1", Fields::new(), Some(&choice)).await.unwrap();
        let rows = seats::put_row(&api, "hub", "m1", &seats::row_model(&choice)).await.unwrap().unwrap();
        let m1 = saved(&api, "m1").await;
        assert_eq!((&m1["coding_agent"], &m1["model"], &m1["title"], &m1["parent_conv_id"]), (&json!("claude_code"), &json!("opus"), &json!("One"), &json!("hub")));
        // Newer than the copy a running turn loaded, so that turn's save keeps the new model.
        assert!(float(&m1["settings_edited"]).unwrap() > 5.0);
        assert_eq!((&rows[0]["model"], &rows[0]["coding_agent"], &rows[0]["name"]), (&json!("claude_code:opus"), &json!("claude_code"), &json!("Search lead")));
        assert_eq!(saved(&api, "hub").await["group_members"][0]["model"], "claude_code:opus");
        assert_eq!(saved(&api, "m2").await["model"], "gpt", "its teammate stays");
        assert_eq!(seats::put_row(&api, "lead", "m1", &Fields::new()).await.unwrap(), None, "no group, no roster");
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn a_group_changes_every_member_and_a_refused_field_changes_nothing() {
        let (api, dir) = team("group").await;
        let lead = json!({"conv_id": "lead"});
        // No plugin host here, so no model is known: the good fields beside it must not be saved.
        let refused = edit(&api, &json!({"group_id": "hub", "model": "claude_code:nope", "thinking": "high", "context_limit": "200k"}), &lead).await;
        assert_eq!(refused.unwrap_err(), "No model 'claude_code:nope' to pick. No model is ready for agents now.");
        for bad in [json!({"group_id": "hub", "thinking": "high", "context_limit": "lots"}), json!({"group_id": "hub", "ducky": "x", "thinking": "high"}), json!({"group_id": "hub"})] {
            assert!(edit(&api, &bad, &lead).await.is_err(), "{bad}");
        }
        for id in ["m1", "m2"] {
            let conv = saved(&api, id).await;
            assert_eq!((field(&conv, "model"), normalize_thinking_effort(&field(&conv, "thinking_effort"))), ("gpt".into(), "off".into()), "{id} is as it was");
            assert_eq!(float(&conv["context_limit_tokens"]).unwrap_or(0.0), 0.0);
        }
        let out = edit(&api, &json!({"group_id": "hub", "thinking": "high", "context_limit": "200k"}), &lead).await.unwrap();
        let m1 = rows(&out["changed"]).find(|row| row["conv_id"] == "m1").unwrap();
        assert_eq!(
            *m1,
            json!({"conv_id": "m1", "title": "One", "ducky": "Search lead", "model": "codex:gpt", "thinking": "high", "context_limit": 200_000, "working_now": false})
        );
        assert_eq!(out["changed"].as_array().unwrap().len(), 2);
        assert_eq!(saved(&api, "m2").await["thinking_effort"], "high");
        // One chat, back to the usual limit; the lead has no model, so no level fits it.
        let out = edit(&api, &json!({"conv_id": "m2", "context_limit": "default"}), &lead).await.unwrap();
        assert_eq!(out["changed"][0].get("context_limit"), None);
        assert_eq!(float(&saved(&api, "m1").await["context_limit_tokens"]), Some(200_000.0));
        assert!(edit(&api, &json!({"thinking": "high"}), &lead).await.unwrap_err().contains("has no model yet"));
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[test]
    fn the_agent_list_names_a_model_as_it_is_picked() {
        let row = |conv: Value| {
            let mut row = Fields::new();
            describe(&conv, &mut row);
            Value::Object(row)
        };
        assert_eq!(row(json!({"coding_agent": "claude_code", "model": "opus", "thinking_effort": "high"})), json!({"model": "claude_code:opus", "thinking": "high"}));
        assert_eq!(row(json!({"coding_agent": "ducky", "provider": "openai", "model": "gpt", "thinking_effort": "off"})), json!({"model": "openai:gpt"}));
        assert_eq!(row(json!({"id": "bare"})), json!({}));
    }

    #[test]
    fn menus_merge_isolated_hosts_and_match_case_insensitively_and_by_alias() {
        let shared_agents = json!({"agents": [
            {"id": "claude-code", "models": [{"id": "claude-opus-4-6", "thinking_menu": null}]},
            {"id": "codex", "models": []},
        ]});
        let isolated_agents = json!({"agents": [
            {"id": "claude_code", "models": [{"id": "claude-opus-4-6", "aliases": ["opus", "claude-opus"], "thinking_menu": {"levels": [{"id": "low"}, {"id": "high"}, {"id": "max"}]}}]},
            {"id": "codex", "models": [{"id": "gpt-5.4", "aliases": ["gpt-5"], "thinking_menu": {"levels": [{"id": "medium"}, {"id": "xhigh"}]}}]},
        ]});
        let shared_models = json!({"models": [{"id": "gpt-5.4", "provider_key": "openai", "aliases": ["gpt5"], "thinking_menu": null}]});
        let isolated_models = json!({"models": [{"id": "gpt-5.4", "provider_key": "openai", "aliases": ["gpt5"], "thinking_menu": {"levels": [{"id": "high"}]}}]});
        let merged = Menus::from_answers(vec![Ok(shared_agents), Err("down".into()), Ok(isolated_agents)], vec![Ok(shared_models), Ok(isolated_models)]);
        assert_eq!(merged.levels(&on("claude_code", "", "CLAUDE-OPUS-4-6")).unwrap(), ["off", "low", "high", "max"]);
        assert_eq!(merged.levels(&on("claude_code", "", "OPUS")).unwrap(), ["off", "low", "high", "max"]);
        assert_eq!(merged.levels(&on("codex", "", "gpt-5")).unwrap(), ["off", "medium", "xhigh"]);
        assert_eq!(merged.levels(&on("ducky", "openai", "GPT5")).unwrap(), ["off", "high"]);
    }

    #[tokio::test]
    async fn edit_accepts_effort_alias_and_resolve_thinking_validates_empty_model() {
        let (api, dir) = team("effort").await;
        let lead = json!({"conv_id": "lead"});
        let out = edit(&api, &json!({"conv_id": "m1", "effort": "max"}), &lead).await.unwrap();
        assert_eq!(out["changed"][0]["thinking"], "max");
        assert_eq!(saved(&api, "m1").await["thinking_effort"], "max");
        let empty_choice = Choice { coding_agent: "ducky".into(), model: String::new(), provider: String::new(), selection: ":".into() };
        assert_eq!(resolve_thinking(&api, &empty_choice, "").await, Ok(None));
        assert!(resolve_thinking(&api, &empty_choice, "high").await.unwrap_err().contains("without a model"));
        let picked = Choice { coding_agent: "codex".into(), model: "gpt".into(), provider: String::new(), selection: "codex:gpt".into() };
        assert_eq!(resolve_thinking(&api, &picked, "HIGH").await, Ok(Some("high".into())));
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
