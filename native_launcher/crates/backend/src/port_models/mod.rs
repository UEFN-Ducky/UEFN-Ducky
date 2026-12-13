//! Models, gateway accounts and coding-agent CLIs: the panel calls of
//! `frontend/ui_web/panel_api_settings.py` (and `panel_api_store.py`'s allowed models) that
//! [`crate::agent::providers::panel`] did not take yet.
//!
//! What reads or writes Ducky's own state runs here. What runs a gateway plugin's code (a
//! CLI's detect, login and logout, the model lists, a gateway's usage, the Store's starter
//! installs) is the same call to the shared plugin host ([`FORWARDED`]), whose `panel_method`
//! op answers it as the app's mixin did; a host that does not know the method answers
//! `{ok: false, error}`.
//! ponytail: forwarded calls go to the shared host; a gateway in an isolated host answers
//! there once `panel_methods` routes by gateway (`gateway_host`).

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::agent::cli::agents::{agent_key, Registration, Registry};
use crate::agent::providers::accounts::{secret_name, Accounts, DEFAULT};
use crate::agent::providers::models::{chat_model_choice, Catalog};
use crate::agent::providers::{secrets, usage_log};
use crate::agent::turn::state::RUNS;
use crate::api::{Api, Method, Reach};
use crate::plugins::panel_methods::{forward, Route};
use crate::store::chat_messages::Save;
use crate::store::pyjson::{int, pystr, repr, truthy};

type Fields = Map<String, Value>;

/// The calls whose work is a gateway plugin's: the same name and arguments to the plugin host.
pub const FORWARDED: &[&str] = &[
    "detect_coding_agent_cli",
    "coding_agent_login",
    "coding_agent_login_submit",
    "coding_agent_login_status",
    "coding_agent_login_cancel",
    "coding_agent_logout",
    "gateway_account_usage",
    "get_gateway_usage",
    "get_models",
    "get_models_catalog",
    "gateway_account_status",
    "logout_gateway_account",
    "ensure_starter_llm_gateways",
    // Keys and the coding-agent list read plugin state (gateway rows, resolve_gateway_credential,
    // each gateway's own test_key, the CLI detect cache): the host answers them.
    "get_key_status",
    "has_any_api_key",
    "test_key",
    "list_coding_agents",
];

/// The panel calls answered here, by their name in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! own {
        ($($name:ident,)*) => {
            [$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone }),)*]
        };
    }
    macro_rules! forwarded {
        ($($name:literal,)*) => {
            [$(($name, Method {
                run: |api, args| Box::pin(forward(api, $name, Route::Shared, args)),
                // A key check sends the saved key out: Ducky's own window only (Python's REMOTE_DENY).
                reach: if $name == "test_key" { Reach::Window } else { Reach::Anyone },
            }),)*]
        };
    }
    let mut out = HashMap::from(own! {
        set_model, get_provider_usage, get_ducky_usage,
        list_gateway_accounts, remove_gateway_account, login_gateway_account,
        adopt_default_model, set_conversation_coding_agent,
    });
    out.extend(forwarded! {
        "detect_coding_agent_cli", "coding_agent_login", "coding_agent_login_submit", "coding_agent_login_status",
        "coding_agent_login_cancel", "coding_agent_logout", "gateway_account_usage", "get_gateway_usage",
        "get_models", "get_models_catalog", "gateway_account_status", "logout_gateway_account",
        "ensure_starter_llm_gateways", "get_key_status", "has_any_api_key", "test_key", "list_coding_agents",
    });
    out
}

/// `str(value or "")`.
fn arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `int(days or 7)`.
fn days(args: &Fields) -> i64 {
    args.get("days").filter(|v| truthy(v)).map(int).unwrap_or(7)
}

fn failed(err: crate::store::Error) -> String {
    err.0
}

/// One call to the shared plugin host, as a dict: `{ok: false, error}` when it failed.
async fn host(api: &Arc<Api>, method: &str, args: Value) -> Value {
    let args = args.as_object().cloned().unwrap_or_default();
    forward(Arc::clone(api), method, Route::Shared, args).await.unwrap_or_else(|error| json!({"ok": false, "error": error}))
}

/// `get_contributions()`: every host's, merged; `{}` with no host running.
async fn contributions() -> Arc<Value> {
    crate::plugins::panel_methods::contributions().await
}

fn list_of(contrib: &Value, name: &str) -> Vec<Value> {
    contrib[name].as_array().cloned().unwrap_or_default()
}

// --------------------------------------------------------------------------- settings

/// `set_model`: the agent's model (and its provider when given). Answers null.
pub async fn set_model(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mut fields = Fields::from_iter([("agent_model".to_string(), json!(arg(&args, "model_id")))]);
    let provider = arg(&args, "provider");
    if !provider.is_empty() {
        fields.insert("agent_provider".into(), json!(provider));
    }
    let repo = api.repos.settings().await.map_err(failed)?;
    let defaults = Fields::from_iter([("agent_model".to_string(), json!("")), ("agent_provider".to_string(), json!(""))]);
    repo.save_fields(fields, defaults, None).await.map_err(failed)?;
    Ok(Value::Null)
}

// --------------------------------------------------------------------------- usage

/// `get_provider_usage`: the usage report of one gateway or coding agent (and the agents of
/// its plugin), or of all, over the last `days`.
pub async fn get_provider_usage(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let contrib = contributions().await;
    let mut rows = list_of(&contrib, "llm_providers");
    rows.extend(list_of(&contrib, "llm_coding_agents"));
    Ok(usage_log::report(&api, &arg(&args, "provider_id"), days(&args), &rows).await)
}

/// `get_ducky_usage`: one ducky's chats and tokens; a profile id alone names it.
pub async fn get_ducky_usage(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = arg(&args, "profile_id").trim().to_string();
    let mut name = arg(&args, "ducky_name").trim().to_string();
    if !pid.is_empty() && name.is_empty() {
        if let Some(profile) = crate::api::chats::for_teams::agent_profile(&api, &pid).await? {
            name = profile.get("name").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
        }
    }
    Ok(usage_log::ducky_report(&api, &name, &pid, days(&args)).await)
}

// --------------------------------------------------------------------------- accounts

fn provider_of(args: &Fields) -> String {
    arg(args, "provider").trim().to_lowercase()
}

fn accounts_changed(api: &Api, provider: &str) {
    api.publish(vec![json!({"type": "gateway_accounts_changed", "provider": provider})]);
}

/// `list_gateway_accounts`: each account; a key account says whether it holds a key, a
/// login its CLI's status (null while the plugin host still asks).
pub async fn list_gateway_accounts(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let p = provider_of(&args);
    if p.is_empty() {
        return Ok(json!({"ok": false, "error": "provider required"}));
    }
    let accounts = Accounts::new(api.repos.data_dir());
    let store = api.repos.store().await.map_err(failed)?;
    let listed = accounts.list(&p).await.map_err(failed)?;
    let logins: Vec<&str> = listed.iter().filter(|a| a.kind == "login").map(|a| a.id.as_str()).collect();
    let statuses = if logins.is_empty() { Value::Null } else { host(&api, "gateway_login_statuses", json!({"provider": p, "ids": logins})).await["statuses"].clone() };
    let mut rows = Vec::new();
    for a in &listed {
        let mut row = a.to_json();
        if a.kind == "login" {
            row["status"] = statuses.get(&a.id).cloned().unwrap_or(Value::Null);
        } else {
            row["has_key"] = json!(accounts.key(store, &p, &a.id).await.map_err(failed)?.is_some_and(|k| !k.is_empty()));
        }
        rows.push(row);
    }
    let default = listed.iter().find(|a| a.active).map(|a| a.id.clone()).unwrap_or_default();
    let auto_switch = accounts.auto_switch(&p).await.map_err(failed)?;
    Ok(json!({"ok": true, "accounts": rows, "auto_switch": auto_switch, "default": default}))
}

/// `remove_account`'s state part on `accounts.json`: the row, its limit and the chats that
/// picked it go; the default for new chats moves to the next account. Answers the row's kind.
/// ponytail: [`Accounts`] keeps its lock to itself, so a removal racing another account edit
/// of this backend can lose that edit (as between the two backends); add `remove` to
/// `Accounts` when its lane opens.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn remove_row(root: &std::path::Path, provider: &str, id: &str) -> Result<String, String> {
    let path = root.join("accounts.json");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut data = serde_json::from_str::<Value>(&text).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
    let p = &mut data["providers"][provider];
    if !p.is_object() {
        *p = json!({});
    }
    if !p["accounts"].is_array() {
        p["accounts"] = json!([]);
    }
    let id_of = |row: &Value| pystr(&row["id"]);
    if !truthy(&p["no_default"]) && !p["accounts"].as_array().into_iter().flatten().any(|row| id_of(row) == DEFAULT) {
        p["accounts"].as_array_mut().expect("a list").insert(0, json!({"id": DEFAULT, "label": "Default", "kind": ""}));
    }
    let ids: Vec<String> = p["accounts"].as_array().into_iter().flatten().map(id_of).collect();
    let active = p["active"].as_str().filter(|a| !a.is_empty()).unwrap_or(DEFAULT).to_string();
    let active = if ids.contains(&active) { active } else { ids.first().cloned().unwrap_or_else(|| DEFAULT.into()) };
    let Some(index) = ids.iter().position(|known| known == id) else { return Err(format!("no account {}", repr(&json!(id)))) };
    let row = p["accounts"].as_array_mut().expect("a list").remove(index);
    if id == DEFAULT {
        p["no_default"] = json!(true);
    }
    if let Some(exhausted) = p.get_mut("exhausted").and_then(Value::as_object_mut) {
        exhausted.remove(id);
    }
    if active == id {
        let rest: Vec<String> = p["accounts"].as_array().into_iter().flatten().map(id_of).collect();
        p["active"] = json!(rest.get(index.min(rest.len().saturating_sub(1))).cloned().unwrap_or_else(|| DEFAULT.into()));
    }
    if let Some(chats) = data.get_mut("chat_accounts").and_then(Value::as_object_mut) {
        chats.retain(|_, picked| {
            let Some(map) = picked.as_object_mut() else { return true };
            if map.get(provider).and_then(Value::as_str) != Some(id) {
                return true;
            }
            map.remove(provider);
            !map.is_empty()
        });
    }
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let tmp = root.join(format!("accounts.json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(&data).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(pystr(&row["kind"]))
}

/// `remove_gateway_account`: forget one account, its key and its config folder; removing
/// a `default` login also signs its CLI out (the plugin's `account_logout`).
pub async fn remove_gateway_account(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let p = provider_of(&args);
    if p.is_empty() {
        return Ok(json!({"ok": false, "error": "provider required"}));
    }
    let id = arg(&args, "account");
    let root = api.repos.data_dir().to_path_buf();
    let (provider, account) = (p.clone(), id.clone());
    let kind = match tokio::task::spawn_blocking(move || remove_row(&root, &provider, &account)).await.map_err(|e| e.to_string())? {
        Ok(kind) => kind,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    if id == DEFAULT {
        // The plugin knows whether a row with no kind is a login; a failed logout leaves its files.
        let _ = host(&api, "gateway_default_logout", json!({"provider": p, "kind": kind})).await;
    }
    let store = api.repos.store().await.map_err(failed)?;
    secrets::clear_key(store, &secret_name(&p, &id)).await.map_err(failed)?;
    let folder = api.repos.data_dir().join("coding_agents").join("accounts").join(&p).join(&id);
    // remove_dir_all removes links (junctions too) without following them, as `_remove_tree`.
    let _ = tokio::fs::remove_dir_all(folder).await;
    accounts_changed(&api, &p);
    Ok(json!({"ok": true}))
}

/// `'…'` for PowerShell, `'…'` with `'\''` for bash: one argument as typed in that shell.
fn quoted(arg: &str, powershell: bool) -> String {
    if powershell { format!("'{}'", arg.replace('\'', "''")) } else { format!("'{}'", arg.replace('\'', r"'\''")) }
}

/// `login_gateway_account`: the plugin's sign-in for one account: in the browser (the
/// table polls the status), the link-and-code modal, or a listed terminal tab running its
/// login command.
/// ponytail: the tab is the shell with the command typed into it (Python ran the command as
/// the tab's process); the person sees the same command and its prompts.
pub async fn login_gateway_account(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let p = provider_of(&args);
    if p.is_empty() {
        return Ok(json!({"ok": false, "error": "provider required"}));
    }
    let cmd = host(&api, "gateway_account_login", json!({"provider": p, "account": arg(&args, "account")})).await;
    if cmd["ok"] == false {
        return Ok(json!({"ok": false, "error": cmd["error"]}));
    }
    if truthy(&cmd["browser"]) {
        return Ok(json!({"ok": true, "waiting": true, "message": cmd["message"]}));
    }
    if truthy(&cmd["code_modal"]) {
        return Ok(json!({"ok": true, "code_modal": true}));
    }
    let argv: Vec<String> = cmd["argv"].as_array().into_iter().flatten().map(pystr).collect();
    if argv.is_empty() {
        return Ok(json!({"ok": false, "error": format!("{p} returned no login command")}));
    }
    let env: Vec<(String, String)> = cmd["env"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), pystr(v))).collect();
    let settings = crate::api::settings::load(&api).await?;
    let cwd = pystr(settings.get("uefn_project_root")).trim().to_string();
    let cwd = if cwd.is_empty() { ".".to_string() } else { cwd };
    let powershell = cfg!(windows);
    let shell = if powershell { "powershell" } else { "bash" };
    let manager = &crate::terminals::manager::MANAGER;
    let spawn = manager.spawn(&api, shell, &cwd, &format!("Login: {p}"), true, &arg(&args, "conv_id"), false, false, false, &env).await;
    let sid = pystr(spawn.get("session_id").or_else(|| spawn.get("id")).unwrap_or(&Value::Null));
    if spawn["ok"] == false || sid.is_empty() {
        return Ok(json!({"ok": false, "session_id": sid, "error": if truthy(&spawn["error"]) { spawn["error"].clone() } else { json!("terminal failed") }}));
    }
    let line: Vec<String> = argv.iter().map(|a| quoted(a, powershell)).collect();
    let line = if powershell { format!("& {}\r", line.join(" ")) } else { format!("{}\r", line.join(" ")) };
    if let Some(session) = manager.get(&sid) {
        session.write(&line).await?;
    }
    Ok(json!({"ok": true, "session_id": sid}))
}

// --------------------------------------------------------------------------- a chat's model

/// The chat and its project (`load_conversation`), None when there is no such chat.
async fn load_chat(api: &Api, conv_id: &str) -> Result<Option<(String, Fields)>, String> {
    let (who, chats) = (api.repos.who().await.map_err(failed)?, api.repos.chats().await.map_err(failed)?);
    let Some(project_id) = chats.conv_project_id(who.id.clone(), conv_id.to_string()).await.map_err(failed)? else { return Ok(None) };
    let doc = chats.conv_get(who, conv_id.to_string(), Some(project_id.clone()), false).await.map_err(failed)?;
    Ok(doc.and_then(|d| d.as_object().cloned()).map(|d| (project_id, d)))
}

/// `save_conversation` of the chat's fields, then `notify_chats_changed(open_tab=False)`.
async fn save_chat(api: &Api, project_id: &str, mut doc: Fields) -> Result<(), String> {
    let (who, chats) = (api.repos.who().await.map_err(failed)?, api.repos.chats().await.map_err(failed)?);
    doc.remove("messages");
    let event = json!({"type": "chats_changed", "conv_id": doc.get("id"), "title": doc.get("title"), "folder_id": doc.get("folder_id"), "open": false});
    let save = Save { project_id: project_id.to_string(), doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    chats.conv_save(who, save).await.map_err(failed)?;
    api.publish(vec![event]);
    Ok(())
}

fn text(doc: &Fields, name: &str) -> String {
    doc.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `release_held_for_model`: the messages the chat kept while it had no model run now.
async fn release_held(api: &Arc<Api>, conv_id: &str, model: &str, agent: &str) -> Result<(), String> {
    if RUNS.held_for_model(conv_id) == 0 {
        return Ok(());
    }
    let run = crate::panel_chats::methods().get("run_held_messages").map(|m| m.run).ok_or("run_held_messages is not a Rust method")?;
    let args = Fields::from_iter([("conv_id".to_string(), json!(conv_id)), ("model".into(), json!(model)), ("coding_agent".into(), json!(agent))]);
    run(Arc::clone(api), args).await.map(drop)
}

/// The plugin hosts' model catalog (their `model_catalog` op); empty with none.
async fn catalog() -> Catalog {
    crate::agent::providers::models::live_catalog().await
}

/// `normalize_coding_agent`: the agent a name or alias means; one no enabled plugin offers
/// (or any, with no plugin host) is "ducky".
async fn normalize_agent(value: &str) -> String {
    let rows = list_of(&*contributions().await, "llm_coding_agents");
    let registrations = rows
        .iter()
        .map(|row| (agent_key(&pystr(&row["id"])), row["aliases"].as_array().cloned().unwrap_or_default()))
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, aliases)| (id, Registration { aliases, ..Registration::default() }))
        .collect();
    Registry { rows, registrations }.normalize(Some(value))
}

/// `set_conversation_coding_agent`: the chat's agent and model (an empty model clears it);
/// a coding agent drops the gateway unless one is named.
pub async fn set_conversation_coding_agent(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let Some((project_id, mut doc)) = load_chat(&api, &arg(&args, "conv_id")).await? else {
        return Ok(json!({"ok": false, "error": "conversation not found"}));
    };
    let agent = normalize_agent(&arg(&args, "coding_agent")).await;
    let model = arg(&args, "model").trim().to_string();
    let provider = arg(&args, "provider").trim().to_string();
    doc.insert("coding_agent".into(), json!(agent));
    doc.insert("model".into(), json!(model));
    if !provider.is_empty() {
        doc.insert("provider".into(), json!(provider));
    } else if agent != "ducky" {
        doc.insert("provider".into(), json!(""));
    }
    // A settings edit: the pick made while a turn runs outlives that turn's save of its
    // older copy of the chat (Dec 13 2026: Claude Code picked mid-turn went back to Codex).
    doc.insert("settings_edited".into(), json!(crate::store::now()));
    let (cid, provider) = (text(&doc, "id"), text(&doc, "provider"));
    save_chat(&api, &project_id, doc).await?;
    if !model.is_empty() {
        release_held(&api, &cid, &model, &agent).await?;
    }
    Ok(json!({"ok": true, "coding_agent": agent, "model": model, "provider": provider}))
}

/// `adopt_default_model`: a Ducky chat with no model takes the Default Model (agent and
/// model), else a gateway's fallback model; with neither, it says why and how many
/// messages wait for a pick. `keep_agent`: a branded chat stays on Ducky's own agent.
pub async fn adopt_default_model(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let Some((project_id, mut doc)) = load_chat(&api, &arg(&args, "conv_id")).await? else {
        return Ok(json!({"ok": false, "error": "conversation not found"}));
    };
    let cid = text(&doc, "id");
    let agent = { let a = text(&doc, "coding_agent"); if a.is_empty() { "ducky".to_string() } else { a } };
    let (model, provider) = (text(&doc, "model"), text(&doc, "provider"));
    if !model.trim().is_empty() || agent != "ducky" || doc.get("is_group").is_some_and(truthy) {
        if !model.trim().is_empty() {
            release_held(&api, &cid, &model, &agent).await?;
        }
        return Ok(json!({"ok": true, "coding_agent": agent, "model": model, "provider": provider}));
    }
    let settings = crate::api::settings::load(&api).await?;
    let default_model = pystr(settings.get("default_model"));
    let (choice, why) = chat_model_choice(&catalog().await, &default_model, args.get("keep_agent").is_some_and(truthy));
    let Some(choice) = choice else {
        return Ok(json!({"ok": false, "error": why, "held": RUNS.held_for_model(&cid)}));
    };
    let provider = if !choice.provider.is_empty() { choice.provider.clone() } else if choice.coding_agent != "ducky" { String::new() } else { provider };
    doc.insert("coding_agent".into(), json!(choice.coding_agent));
    doc.insert("model".into(), json!(choice.model));
    doc.insert("provider".into(), json!(provider));
    doc.insert("settings_edited".into(), json!(crate::store::now()));
    save_chat(&api, &project_id, doc).await?;
    release_held(&api, &cid, &choice.model, &choice.coding_agent).await?;
    Ok(json!({"ok": true, "coding_agent": choice.coding_agent, "model": choice.model, "provider": provider}))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // test setup, not an async worker
mod tests {
    use super::*;

    #[test]
    fn every_method_is_in_the_contract_and_forwarded_ones_are_listed() {
        let table = methods();
        for name in table.keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
        for name in FORWARDED {
            assert!(table.contains_key(name), "{name} is not in methods()");
        }
        assert_eq!(table.len(), 8 + FORWARDED.len());
    }

    /// Setup sends only the ticked plugins: `ids` reaches the plugin host by name, and an old
    /// caller's `[force]` still means the whole bundle (no `ids`).
    #[test]
    fn the_starter_install_forwards_only_the_ticked_ids() {
        use crate::api::router::named;
        let picked = named("ensure_starter_llm_gateways", Some(&json!([true, ["anthropic", "uefn"]]))).unwrap();
        assert_eq!(Value::Object(picked), json!({"force": true, "ids": ["anthropic", "uefn"]}));
        let all = named("ensure_starter_llm_gateways", Some(&json!([true]))).unwrap();
        assert_eq!(Value::Object(all), json!({"force": true}));
    }

    #[test]
    fn a_removed_account_takes_its_chats_and_the_default_moves_on() {
        let root = std::env::temp_dir().join(format!("ducky-port-models-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&root).unwrap();
        let state = json!({
            "providers": {"openai": {"accounts": [{"id": "default", "label": "Default", "kind": "key"}, {"id": "ab12", "label": "Work", "kind": "key"}], "active": "default", "exhausted": {"default": 9e12}}},
            "chat_accounts": {"c1": {"openai": "default"}, "c2": {"openai": "ab12", "anthropic": "default"}},
        });
        std::fs::write(root.join("accounts.json"), state.to_string()).unwrap();
        assert_eq!(remove_row(&root, "openai", "default").unwrap(), "key");
        let after: Value = serde_json::from_str(&std::fs::read_to_string(root.join("accounts.json")).unwrap()).unwrap();
        let p = &after["providers"]["openai"];
        assert_eq!(p["accounts"], json!([{"id": "ab12", "label": "Work", "kind": "key"}]));
        assert_eq!((p["active"].clone(), p["no_default"].clone(), p["exhausted"].clone()), (json!("ab12"), json!(true), json!({})));
        assert_eq!(after["chat_accounts"], json!({"c2": {"openai": "ab12", "anthropic": "default"}}));
        assert_eq!(remove_row(&root, "openai", "nope").unwrap_err(), "no account 'nope'");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_login_command_is_quoted_for_its_shell() {
        assert_eq!(quoted("it's", true), "'it''s'");
        assert_eq!(quoted("it's", false), r"'it'\''s'");
    }
}
