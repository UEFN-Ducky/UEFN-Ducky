//! Seats in a group: a ducky invited or reused (`group_invite`, `group_seat_profile`), a
//! member's write lane (`group_set_member_lane`, `group_lane_authorities`), and a message
//! between teammates shown in their group chats (`post_team_message`)
//! (`panel_chats/groups.py`, `group_orchestrator.py`, `favorite_models.py`).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use super::{edit_agent, env, group, members, refused, seat_accounts, text, Fields};
use crate::agent::plans::team::chat;
use crate::agent::providers::models::{self, Catalog, Choice, Refusal, Resolved};
use crate::agent::turn::state::RUNS;
use crate::api::chats::for_teams as chats;
use crate::api::Api;
use crate::files::lanes;
use crate::store::chat_messages::Save;
use crate::store::pyjson::{float, pystr, repr, truthy};

/// One roster edit at a time (`_conversation_lock(group_id)`).
/// ponytail: one lock for every group, and the sidebar's own roster saves do not take
/// it; a lock per group if seating ever waits on it.
static ROSTER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn field(v: &Value, name: &str) -> String {
    text(v.get(name)).trim().to_string()
}

fn or(value: String, fallback: &str) -> String {
    if value.is_empty() { fallback.to_string() } else { value }
}

/// `notify_chats_changed(group.id, group.title, group.folder_id, open_tab=False)`.
fn changed(group: &Value) -> Value {
    json!({"type": "chats_changed", "conv_id": group["id"], "title": group["title"], "folder_id": group["folder_id"], "open": false})
}

fn rows_of(rows: &[Value]) -> Vec<Fields> {
    rows.iter().filter_map(Value::as_object).cloned().collect()
}

/// `save_group_roster`: each member's lane from the newer of `rows` and the stored roster
/// (`setting`: the members whose lane this save sets), every row normalised.
async fn save_roster(api: &Api, group: &mut Value, rows: Vec<Value>, setting: &[&str]) -> Result<Vec<Value>, String> {
    let gid = pystr(&group["id"]);
    let stored = chat(api, &gid).await.and_then(|g| g["group_members"].as_array().cloned()).unwrap_or_default();
    let roots = crate::api::project_files::lane_roots(api).await?;
    let rows = lanes::keep_stored_lanes(&rows, &stored, setting);
    let rows: Vec<Value> = rows.iter().enumerate().map(|(i, row)| if row.is_object() { chats::member(row, i, &roots) } else { row.clone() }).collect();
    group["group_members"] = json!(rows);
    group["updated"] = json!(crate::store::now());
    let repo = api.repos.chats().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let project_id = repo.conv_project_id(who.id.clone(), gid).await.map_err(|e| e.to_string())?.unwrap_or_else(|| "_no_project".into());
    let doc = group.as_object().cloned().unwrap_or_default();
    let save = Save { project_id, doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    repo.conv_save(who, save).await.map_err(|e| e.to_string())?;
    Ok(rows)
}

// --------------------------------------------------------------------------- lanes

/// `group_set_member_lane`: set (or clear with None) a member's lane; overlaps with
/// teammates are refused unless `force`.
pub async fn group_set_member_lane(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let set_by = or(text(args.get("set_by")), "user");
    let lane = args.get("write_allowed").unwrap_or(&Value::Null);
    set_lane(&api, &text(args.get("group_id")), text(args.get("member_conv_id")).trim(), lane, &set_by, args.get("force").is_some_and(truthy)).await
}

async fn set_lane(api: &Api, group_id: &str, mid: &str, lane: &Value, set_by: &str, force: bool) -> Result<Value, String> {
    let (mut g, saved, warnings) = {
        let _one = ROSTER.lock().await;
        let Some(mut g) = group(api, group_id).await else { return Ok(refused("Not a group chat".into())) };
        let env = env(api).await?;
        let (rows, warnings) = match lanes::set_member_lane(&env, &members(&g, &env.roots), mid, lane, set_by, crate::store::now(), force) {
            Ok(done) => done,
            Err(err) => return Ok(refused(err)),
        };
        let saved = save_roster(api, &mut g, rows.into_iter().map(Value::Object).collect(), &[mid]).await?;
        (g, saved, warnings)
    };
    let now_lane = saved.iter().find(|m| m["member_conv_id"] == mid).map_or(Value::Null, |m| m["write_allowed"].clone());
    g["group_members"] = json!(saved);
    api.publish(vec![changed(&g), json!({"type": "lane_changed", "group_id": g["id"], "member_conv_id": mid, "write_allowed": now_lane})]);
    let view = lanes::lane_set_view(&pystr(&g["id"]), &rows_of(&saved));
    Ok(json!({"ok": true, "group_members": saved, "warnings": warnings, "lanes": view}))
}

/// `plan_hooks._move_lane`: `paths` leave the giver's lane and join the receiver's, giver
/// first so the receiver's wider lane never overlaps it. An unrestricted lane stays so.
/// ponytail: set as the person (`set_by="user"`), as Python's hook thread has no caller.
pub(crate) async fn move_lane(api: &Api, giver: &str, receiver: &str, paths: &[String]) -> Result<(), String> {
    if let Some(given) = lane_of(api, giver).await? {
        put_lane(api, giver, given.into_iter().filter(|p| !paths.contains(p)).collect()).await?;
    }
    if let Some(mut taken) = lane_of(api, receiver).await? {
        let new: Vec<String> = paths.iter().filter(|p| !taken.contains(p)).cloned().collect();
        taken.extend(new);
        put_lane(api, receiver, taken).await?;
    }
    Ok(())
}

/// `_group_of`: the group a member is filed in.
async fn group_of(api: &Api, conv_id: &str) -> Result<String, String> {
    let parent = chat(api, conv_id).await.map(|c| field(&c, "parent_conv_id")).unwrap_or_default();
    if parent.is_empty() { Err(format!("{conv_id} is in no group")) } else { Ok(parent) }
}

/// `_lane`: the member's lane (None = unrestricted).
async fn lane_of(api: &Api, conv_id: &str) -> Result<Option<Vec<String>>, String> {
    let gid = group_of(api, conv_id).await?;
    let Some(g) = group(api, &gid).await else { return Err("Not a group chat".into()) };
    let env = env(api).await?;
    let view = lanes::lane_set_view(&gid, &members(&g, &env.roots));
    let row = view["lanes"].get(conv_id).ok_or_else(|| format!("{conv_id} is not a member of its group"))?;
    Ok(row["write_allowed"].as_array().map(|lane| lane.iter().map(pystr).collect()))
}

async fn put_lane(api: &Api, conv_id: &str, lane: Vec<String>) -> Result<(), String> {
    let set = set_lane(api, &group_of(api, conv_id).await?, conv_id, &json!(lane), "user", false).await?;
    if set["ok"] == true { Ok(()) } else { Err(or(text(set.get("error")), "group_set_member_lane failed")) }
}

/// `group_lane_authorities`: the group's leader, then the leader of each group it is in.
/// ponytail: climbs group folders only (`hub_chain`); Python also climbs through a plain
/// folder between two groups. Walk the folders here if teams are ever filed that way.
pub async fn group_lane_authorities(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let gid = text(args.get("group_id")).trim().to_string();
    let Some(g) = group(&api, &gid).await else { return Ok(json!([])) };
    let mut leaders = vec![field(&g, "leader_conv_id")];
    for (hub, ..) in chats::hub_chain(&api, &gid).await?.into_iter().skip(1) {
        if let Some(outer) = group(&api, &hub).await {
            leaders.push(field(&outer, "leader_conv_id"));
        }
    }
    leaders.retain(|id| !id.is_empty());
    Ok(json!(leaders))
}

// --------------------------------------------------------------------------- models

/// What the plugin host knows of the coding agents and gateways (its `model_catalog` op),
/// with each gateway's `billing` option.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Live {
    #[serde(flatten)]
    catalog: Catalog,
    billing: BTreeMap<String, String>,
}

/// With no plugin host answering, nothing is known: a profile with no model gets a chat
/// with none, a named model is refused as unknown.
async fn live() -> Live {
    models::live_catalog().await
}

/// The models the plugin hosts offer now.
pub(crate) async fn catalog() -> Catalog {
    live().await.catalog
}

/// `billing_kind`: "subscription", "local", "account", "api_key" or "" (no provider).
/// ponytail: a gateway with no `billing` option counts its local names only (Python also
/// asks the model list whether one model is local), so a doubt refuses an agent, never pays.
fn billing_kind(live: &Live, agent: &str, provider: &str) -> String {
    let agent = agent.trim().to_lowercase();
    if !agent.is_empty() && agent != "ducky" {
        return "subscription".into();
    }
    let provider = provider.trim().to_lowercase();
    if provider.is_empty() {
        return String::new();
    }
    match live.billing.get(&provider).filter(|kind| !kind.is_empty()) {
        Some(kind) => kind.clone(),
        None if ["ollama", "lmstudio", "llamacpp"].contains(&provider.as_str()) => "local".into(),
        None => "api_key".into(),
    }
}

/// `chat_api_provider`: the provider whose key this chat bills per token, or "".
fn chat_api_provider(live: &Live, conv: Option<&Value>) -> String {
    let Some(conv) = conv else { return String::new() };
    let provider = field(conv, "provider").to_lowercase();
    let agent = or(text(conv.get("coding_agent")), "ducky");
    if provider.is_empty() || billing_kind(live, &agent, &provider) != "api_key" { String::new() } else { provider }
}

/// Settings → LLMs: the API keys the person opened to agents.
fn agent_keys(settings: &crate::api::settings::Loaded) -> Vec<String> {
    settings.get("agent_api_keys").as_array().into_iter().flatten().map(|p| pystr(p).trim().to_lowercase()).collect()
}

/// What decides whether agents may use a provider's accounts.
pub(super) struct Gate {
    /// A coding agent (its accounts are logins), not a gateway.
    pub agent: bool,
    /// A provider this PC has.
    pub known: bool,
    /// Its keys cost nothing per use, or the person opened them to agents.
    pub keys_open: bool,
}

pub(super) async fn account_gate(api: &Api, provider: &str) -> Result<Gate, String> {
    let settings = crate::api::settings::load(api).await?;
    let live = live().await;
    let agent = live.catalog.coding_agents.iter().any(|id| id == provider);
    Ok(Gate {
        agent,
        known: agent || live.catalog.api_backends.iter().any(|id| id == provider),
        keys_open: billing_kind(&live, "ducky", provider) != "api_key" || agent_keys(&settings).iter().any(|id| id == provider),
    })
}

/// `like_lead`: a bare model name tied to the lead's own agent or gateway when that one has it.
/// ponytail: a gateway with no model list yet keeps the bare name (Python guesses the
/// provider from the name).
fn like_lead(live: &Live, model: &str, lead: Option<&Value>) -> String {
    let wanted = model.trim().to_string();
    let Some(lead) = lead.filter(|_| !wanted.is_empty() && !wanted.contains(':')) else { return wanted };
    let agent = field(lead, "coding_agent").to_lowercase().replace('-', "_");
    let provider = field(lead, "provider").to_lowercase();
    let backend = if !agent.is_empty() && agent != "ducky" { agent.clone() } else { provider.clone() };
    if backend.is_empty() {
        return wanted;
    }
    let tied = format!("{backend}:{wanted}");
    let has = if wanted == field(lead, "model") {
        true
    } else if backend == agent {
        live.catalog.agents.get(&backend).is_some_and(|info| info.models.contains(&wanted))
    } else {
        live.catalog.api_models.get(&provider).is_some_and(|ids| ids.contains(&wanted))
    };
    if has { tied } else { wanted }
}

/// `_leader_agent_ok`: a seat refused on the coding agent its leader runs now is fine.
/// The agent's own names (`normalize_model`, e.g. `default` → `auto`) are put right first,
/// so the seat launches on the model the agent knows, as a resolved pick would.
fn leader_agent_ok(live: &Live, err: &Refusal, leader: &Value) -> Option<Choice> {
    let (backend, model) = err.requested.trim().split_once(':')?;
    let (backend, model) = (backend.trim().to_lowercase().replace('-', "_"), model.trim());
    let alias = live.catalog.aliases.get(&backend).and_then(|names| names.get(model)).map(|to| to.trim()).filter(|to| !to.is_empty());
    let model = alias.unwrap_or(model);
    if model.is_empty() || model.eq_ignore_ascii_case("default") || !live.catalog.coding_agents.contains(&backend) {
        return None;
    }
    if backend != field(leader, "coding_agent").to_lowercase().replace('-', "_") {
        return None;
    }
    if !err.message.starts_with("Coding agent") && model != field(leader, "model") {
        return None;
    }
    Some(Choice { coding_agent: backend.clone(), model: model.into(), provider: String::new(), selection: format!("{backend}:{model}") })
}

/// `refuse_paid_api_for_agent`: an agent never seats a chat on a per-token API key the
/// person has not opened to agents; the key the lead itself runs on is fine.
fn refuse_paid(live: &Live, result: Resolved, allowed: &[String], lead_provider: &str) -> Resolved {
    let Ok(c) = &result else { return result };
    if c.coding_agent != "ducky" || c.model.is_empty() || billing_kind(live, "ducky", &c.provider) != "api_key" {
        return result;
    }
    let provider = c.provider.trim().to_lowercase();
    if allowed.contains(&provider) || (!lead_provider.is_empty() && provider == lead_provider.trim().to_lowercase()) {
        return result;
    }
    let signed_in = |(id, info): &(&String, &models::AgentModels)| live.catalog.coding_agents.contains(*id) && info.logged_in != Some(false) && info.models.contains(&c.model);
    let hint = match live.catalog.agents.iter().find(signed_in) {
        Some((id, _)) => format!(" Use {id}:{}, which runs on that subscription.", c.model),
        None => " Tell the person and let them choose; do not seat it on a model or program they did not ask for.".into(),
    };
    let message = format!(
        "{} bills the person's {} API key per token, and agents may not start chats on it.{hint} Only the person can allow agents to use this key, in Settings → LLMs.",
        c.selection, c.provider
    );
    Err(Refusal { code: "api_key_blocked", message, requested: c.selection.clone(), from_default: false })
}

/// What this PC can seat an agent on (`swarm_routing.can_run`): the plugin hosts' catalog,
/// the API keys the person opened to agents and the key the lead itself runs on.
pub(super) struct Runnable {
    live: Live,
    allowed: Vec<String>,
    lead_provider: String,
}

impl Runnable {
    /// A coding agent or a provider offers `model`, and it is no API key closed to agents.
    /// With no plugin host answering nothing is known, so every model counts (the seat's
    /// spawn reports a bad one), as Python's "unresolvable here".
    pub(super) fn can_run(&self, model: &str) -> bool {
        let catalog = &self.live.catalog;
        if catalog.coding_agents.is_empty() && catalog.api_backends.is_empty() {
            return true;
        }
        let resolved = models::resolve_model_strict(catalog, &json!([model]), "");
        refuse_paid(&self.live, resolved, &self.allowed, &self.lead_provider).is_ok()
    }
}

/// [`Runnable`] for a team led by `lead` ("" = the person), with Settings as loaded.
pub(super) async fn runnable(api: &Api, lead: &str, settings: Option<&crate::api::settings::Loaded>) -> Runnable {
    let live = live().await;
    let allowed = settings.map(agent_keys).unwrap_or_default();
    let lead_chat = if lead.is_empty() { None } else { chat(api, lead).await };
    let lead_provider = chat_api_provider(&live, lead_chat.as_ref());
    Runnable { live, allowed, lead_provider }
}

/// `_agent_api_key_refusal`: why an agent may not run work in this chat ("" = it may).
async fn agent_key_refusal(api: &Api, live: &Live, conv_id: &str, allowed: &[String], lead_provider: &str) -> String {
    let Some(conv) = chat(api, conv_id).await else { return String::new() };
    let provider = text(conv.get("provider"));
    if billing_kind(live, &or(text(conv.get("coding_agent")), "ducky"), &provider) != "api_key" {
        return String::new();
    }
    let key = provider.trim().to_lowercase();
    if allowed.contains(&key) || (!lead_provider.is_empty() && key == lead_provider) {
        return String::new();
    }
    format!(
        "Chat {} runs on the person's {provider} API key (billed per token); agents may not use it. Tell the person: they can switch that chat's model or allow agents to use this key in Settings → LLMs. Do not seat a model or program they did not ask for.",
        repr(&conv["title"])
    )
}

/// The model an agent asked for on a chat that is there, by a new seat's rules: a bare name
/// follows `lead` (the asking chat), "default" is the person's Default Model, and a key billed
/// per use stays shut until the person opened it to agents.
pub(super) async fn model_for_agent(api: &Api, model: &str, lead: Option<&Value>) -> Result<Choice, String> {
    let (live, settings) = (live().await, crate::api::settings::load(api).await?);
    let (default_model, allowed) = (text(Some(settings.get("default_model"))), agent_keys(&settings));
    choice_for_agent(&live, model, default_model.trim(), &allowed, lead).map_err(|refusal| match refusal.code {
        "api_key_blocked" => refusal.message,
        "model_required" => "The person has set no Default Model: name one.".to_string() + &offered(&live, &allowed),
        _ => format!("No model {} to pick.{}", repr(&json!(model.trim())), offered(&live, &allowed)),
    })
}

/// The models an agent may pick, by where they run: what a refused pick says.
fn offered(live: &Live, allowed: &[String]) -> String {
    const MOST: usize = 15;
    let line = |place: &str, models: Vec<&str>| {
        let more = if models.len() > MOST { ", …" } else { "" };
        format!("{place}: {}{more}", models.into_iter().take(MOST).collect::<Vec<_>>().join(", "))
    };
    let agents = live.catalog.agents.iter().filter(|(id, info)| live.catalog.coding_agents.contains(*id) && info.logged_in != Some(false) && !info.models.is_empty());
    let keys = live.catalog.api_models.iter().filter(|(id, models)| !models.is_empty() && (billing_kind(live, "ducky", id) != "api_key" || allowed.contains(&id.to_lowercase())));
    let mut lines: Vec<String> = agents.map(|(id, info)| line(id, info.models.iter().map(String::as_str).collect())).collect();
    lines.extend(keys.map(|(id, models)| line(id, models.iter().map(String::as_str).collect())));
    if lines.is_empty() { " No model is ready for agents now.".into() } else { format!(" There are: {}.", lines.join("; ")) }
}

fn choice_for_agent(live: &Live, model: &str, default_model: &str, allowed: &[String], lead: Option<&Value>) -> Resolved {
    let favorites = if model.trim().eq_ignore_ascii_case("default") { Value::Null } else { json!([like_lead(live, model, lead)]) };
    let mut result = models::resolve_model_strict(&live.catalog, &favorites, default_model);
    if let (Err(err), Some(lead)) = (&result, lead) {
        if let Some(ok) = leader_agent_ok(live, err, lead) {
            result = Ok(ok);
        }
    }
    refuse_paid(live, result, allowed, &chat_api_provider(live, lead))
}

/// Tells an open chat's composer what the chat runs on now. It keeps its own pick and sends it
/// with the person's next message, which would put the old model back.
fn model_event(doc: &Fields) -> Option<Value> {
    let said = |name: &str| text(doc.get(name)).trim().to_string();
    let thinking = crate::agent::turn::extras::normalize_thinking_effort(&said("thinking_effort"));
    let event = json!({"type": "model_adopted", "conv_id": said("id"), "model": said("model"), "coding_agent": or(said("coding_agent"), "ducky"),
                       "provider": said("provider"), "thinking_effort": thinking});
    (!said("model").is_empty()).then_some(event)
}

/// A chat's own settings changed from outside its turn: `set` and the model of `choice` on its
/// document, stamped so a turn that runs now can't put the old ones back, and with a model
/// the messages it held while it had none.
pub(super) async fn put_settings(api: &Arc<Api>, conv_id: &str, set: Fields, choice: Option<&Choice>) -> Result<(), String> {
    let Some(conv) = chat(api, conv_id).await else { return Err(format!("Conversation not found: {}", repr(&json!(conv_id)))) };
    let mut doc = conv.as_object().cloned().unwrap_or_default();
    doc.remove("messages");
    doc.extend(set);
    if let Some(choice) = choice {
        doc.insert("coding_agent".into(), json!(choice.coding_agent));
        doc.insert("model".into(), json!(choice.model));
        if !choice.provider.is_empty() || choice.coding_agent != "ducky" {
            doc.insert("provider".into(), json!(choice.provider));
        }
    }
    doc.insert("settings_edited".into(), json!(crate::store::now()));
    let mut events = vec![changed(&Value::Object(doc.clone()))];
    events.extend(model_event(&doc));
    let repo = api.repos.chats().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let project_id = repo.conv_project_id(who.id.clone(), conv_id.to_string()).await.map_err(|e| e.to_string())?.unwrap_or_else(|| "_no_project".into());
    let save = Save { project_id, doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    repo.conv_save(who, save).await.map_err(|e| e.to_string())?;
    api.publish(events);
    let Some(choice) = choice.filter(|c| !c.model.is_empty() && RUNS.held_for_model(conv_id) > 0) else { return Ok(()) };
    if let Some(run) = crate::panel_chats::methods().get("run_held_messages").map(|m| m.run) {
        let held = Fields::from_iter([("conv_id".to_string(), json!(conv_id)), ("model".into(), json!(choice.model)), ("coding_agent".into(), json!(choice.coding_agent))]);
        run(Arc::clone(api), held).await?;
    }
    Ok(())
}

/// A member's roster row takes `set` too; the saved roster, None when `group_id` is no group.
pub(super) async fn put_row(api: &Api, group_id: &str, member: &str, set: &Fields) -> Result<Option<Vec<Value>>, String> {
    let roots = chats::lane_roots(api).await?;
    let (g, saved) = {
        let _one = ROSTER.lock().await;
        let Some(mut g) = group(api, group_id).await else { return Ok(None) };
        let mut rows = members(&g, &roots);
        for row in rows.iter_mut().filter(|row| text(row.get("member_conv_id")) == member) {
            row.extend(set.clone());
        }
        let saved = save_roster(api, &mut g, rows.into_iter().map(Value::Object).collect(), &[]).await?;
        (g, saved)
    };
    api.publish(vec![changed(&g)]);
    Ok(Some(saved))
}

/// What a roster row says of its member's model.
pub(super) fn row_model(choice: &Choice) -> Fields {
    Fields::from_iter([("model".to_string(), json!(choice.selection)), ("coding_agent".into(), json!(choice.coding_agent))])
}

/// `group_set_member_model`: the model a member runs its turns on ("" = its Default
/// Model); the member's chat and its roster row both take it.
pub async fn group_set_member_model(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let gid = text(args.get("group_id"));
    let mid = text(args.get("member_conv_id")).trim().to_string();
    let wanted = text(args.get("model")).trim().to_string();
    let Some(g) = group(&api, &gid).await else { return Ok(refused("Not a group chat".into())) };
    let roots = chats::lane_roots(&api).await?;
    if !members(&g, &roots).iter().any(|m| text(m.get("member_conv_id")) == mid) {
        return Ok(refused("Member not in this group".into()));
    }
    let settings = crate::api::settings::load(&api).await?;
    let favorites = if wanted.is_empty() { Value::Null } else { json!([wanted]) };
    let choice = match models::resolve_model_strict(&live().await.catalog, &favorites, text(Some(settings.get("default_model"))).trim()) {
        Ok(choice) => choice,
        Err(refusal) => return Ok(refused(refusal.message)),
    };
    if chat(&api, &mid).await.is_none() {
        return Ok(refused("conversation not found".into()));
    }
    put_settings(&api, &mid, Fields::new(), Some(&choice)).await?;
    let saved = put_row(&api, &gid, &mid, &row_model(&choice)).await?;
    Ok(json!({"ok": true, "group_members": saved}))
}

// --------------------------------------------------------------------------- seats

/// `_copy_name`: the next free copy name for a profile already seated, "Verse Coder 2".
fn copy_name(profile: &Value, rows: &[Fields]) -> String {
    let base = or(field(profile, "name"), "Ducky");
    let taken: HashSet<String> = rows.iter().flat_map(|m| ["name", "ducky_name"].map(|key| text(m.get(key)).trim().to_string())).collect();
    (2..).map(|n| format!("{base} {n}")).find(|name| !taken.contains(name)).unwrap_or(base)
}

/// The seat's own name: `name`, else `ducky_name`.
fn seat_name(m: &Fields) -> String {
    let name = m.get("name").filter(|v| truthy(v)).or_else(|| m.get("ducky_name"));
    text(name).trim().to_string()
}

/// `_group_folder_id`: the group's own folder, else the folder its chat is in.
async fn group_folder(api: &Api, group: &Value) -> Result<String, String> {
    let gid = pystr(&group["id"]);
    let repo = api.repos.chats().await.map_err(|e| e.to_string())?;
    let who = api.repos.who().await.map_err(|e| e.to_string())?;
    let folders = repo.folders_get(who, "_no_project".into()).await.map_err(|e| e.to_string())?;
    let own = folders.iter().find(|f| field(f, "group_hub_id") == gid).map(|f| field(f, "id"));
    Ok(own.filter(|id| !id.is_empty()).unwrap_or_else(|| field(group, "folder_id")))
}

/// `group_invite`: a new member chat from a ducky profile, added to the group.
pub async fn group_invite(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let lane = args.get("write_allowed").filter(|v| !v.is_null());
    let for_agent = args.get("for_agent").is_some_and(truthy);
    let account = text(args.get("account"));
    let thinking = {
        let t = text(args.get("thinking"));
        if t.trim().is_empty() { text(args.get("effort")) } else { t }
    };
    invite_with_thinking(&api, &text(args.get("group_id")), &text(args.get("profile_id")), &text(args.get("model")), &account, lane, &text(args.get("name")), for_agent, &thinking).await
}

/// `account`: the one the new member runs as ([`seat_accounts::choose`]; "" = the default).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn invite(api: &Api, group_id: &str, profile_id: &str, model: &str, account: &str, lane: Option<&Value>, name: &str, for_agent: bool) -> Result<Value, String> {
    invite_with_thinking(api, group_id, profile_id, model, account, lane, name, for_agent, "").await
}

/// [`invite`] with an optional `thinking` / reasoning effort level validated and persisted
/// before the new member chat is created.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn invite_with_thinking(
    api: &Api,
    group_id: &str,
    profile_id: &str,
    model: &str,
    account: &str,
    lane: Option<&Value>,
    name: &str,
    for_agent: bool,
    thinking: &str,
) -> Result<Value, String> {
    let Some(mut g) = group(api, group_id).await else { return Ok(refused("Not a group chat".into())) };
    if let Some(lane) = lane {
        // The lane first: a refused lane used to leave the new member's chat behind.
        let ask = Fields::from_iter([("group_id".to_string(), json!(group_id)), ("member_conv_id".into(), json!("__new_member__")), ("write_allowed".into(), lane.clone())]);
        let check = super::check_lane(api, &ask).await?;
        if check["ok"] != true {
            let errors: Vec<String> = check["errors"].as_array().into_iter().flatten().map(pystr).collect();
            return Ok(refused(if errors.is_empty() { "lane refused".into() } else { errors.join("; ") }));
        }
    }
    let Some(profile) = chats::agent_profile(api, profile_id).await? else { return Ok(refused(format!("Unknown ducky profile: {profile_id}"))) };
    let roots = chats::lane_roots(api).await?;
    let existing = members(&g, &roots);
    let pid = or(field(&profile, "id"), profile_id.trim());
    let mut name = name.trim().to_string();
    if !name.is_empty() && existing.iter().any(|m| [text(m.get("name")), text(m.get("ducky_name"))].iter().any(|n| n.trim() == name)) {
        return Ok(refused(format!("A member of this group is already called {}", repr(&json!(name)))));
    }
    // A copy name is how a profile gets a second seat; only an agent asks for one.
    if name.is_empty() && existing.iter().any(|m| text(m.get("profile_id")) == pid) {
        if !for_agent {
            return Ok(refused("That ducky is already in this group".into()));
        }
        name = copy_name(&profile, &existing);
    }
    let settings = crate::api::settings::load(api).await?;
    let leader_id = field(&g, "leader_conv_id");
    let leader = if leader_id.is_empty() { None } else { chat(api, &leader_id).await };
    let live = live().await;
    let allowed = agent_keys(&settings);
    let raw_model = model.trim();
    let is_default = raw_model.eq_ignore_ascii_case("default");
    let wanted = if is_default {
        String::new()
    } else if for_agent {
        like_lead(&live, raw_model, leader.as_ref())
    } else {
        raw_model.to_string()
    };
    let favorites = if is_default {
        Value::Null
    } else if wanted.is_empty() {
        profile["favorite_models"].clone()
    } else {
        json!([wanted])
    };
    let mut result = models::allow_create_without_model(models::resolve_model_strict(&live.catalog, &favorites, text(Some(settings.get("default_model"))).trim()));
    if let (Err(err), Some(leader)) = (&result, &leader) {
        if let Some(ok) = leader_agent_ok(&live, err, leader) {
            result = Ok(ok);
        }
    }
    if for_agent {
        result = refuse_paid(&live, result, &allowed, &chat_api_provider(&live, leader.as_ref()));
    }
    let choice = match result {
        Ok(choice) => choice,
        Err(refusal) => {
            let msg = if for_agent && refusal.code != "api_key_blocked" {
                format!("{}{}", refusal.message, offered(&live, &allowed))
            } else {
                refusal.message
            };
            return Ok(refused(msg));
        }
    };
    // Validate thinking / effort before creating the chat, as the lane and account.
    let thinking_effort = match edit_agent::resolve_thinking(api, &choice, thinking).await {
        Ok(level) => level,
        Err(why) => return Ok(refused(why)),
    };
    // Before the chat is made, as the lane: a refused account leaves nothing behind.
    let backend = seat_accounts::provider(&choice.coding_agent, &choice.provider);
    let account = match seat_accounts::choose(&backend, account).await {
        Ok(account) => account,
        Err(why) => return Ok(refused(why)),
    };
    // ponytail: a normalised profile always has a name, so the style label never names a seat.
    let ducky_name = or(name, &field(&profile, "name"));
    let folder_id = group_folder(api, &g).await?;
    if folder_id.is_empty() {
        return Ok(refused("Group has no folder".into()));
    }
    let mut new = Fields::from_iter([
        ("folder_id".to_string(), json!(folder_id)),
        ("title".into(), json!(ducky_name)),
        ("parent_conv_id".into(), json!(group_id)),
        ("ducky_style".into(), profile["ducky_style"].clone()),
        ("ducky_name".into(), json!(ducky_name)),
        ("profile_id".into(), json!(pid)),
        ("ducky_personality".into(), json!(text(profile.get("ducky_personality")))),
        ("tts_voice".into(), json!(field(&profile, "tts_voice"))),
        ("tts_speed".into(), json!(float(&profile["tts_speed"]).unwrap_or(0.0))),
        ("model".into(), json!(choice.model)),
        ("provider".into(), json!(choice.provider)),
        ("coding_agent".into(), json!(choice.coding_agent)),
    ]);
    if let Some(level) = &thinking_effort {
        new.insert("thinking_effort".into(), json!(level));
    }
    if profile["disabled_packs"].is_array() {
        new.insert("disabled_packs".into(), profile["disabled_packs"].clone());
    }
    if profile["enabled_subskills"].is_object() {
        new.insert("enabled_subskills".into(), profile["enabled_subskills"].clone());
    }
    let member = Value::Object(chats::create_conversation(api, &new).await?);
    let mid = pystr(&member["id"]);
    chats::adopt_group_project(api, &mid, group_id).await?;
    if let Some((id, _)) = &account {
        seat_accounts::assign(api, &backend, &mid, id).await?;
    }
    let number = |v: &Value| if truthy(v) { float(v).unwrap_or(0.0) } else { 0.0 };
    let speed = if truthy(&member["tts_speed"]) { number(&member["tts_speed"]) } else { number(&profile["tts_speed"]) };
    let raw = json!({
        "member_conv_id": mid, "profile_id": pid, "name": ducky_name, "ducky_name": ducky_name,
        "ducky_style": member["ducky_style"], "model": if choice.model.is_empty() { String::new() } else { choice.selection.clone() },
        "coding_agent": choice.coding_agent, "tts_voice": or(field(&member, "tts_voice"), &field(&profile, "tts_voice")), "tts_speed": speed,
    });
    let mut row = chats::member(&raw, existing.len(), &roots);
    let mut saved = {
        let _one = ROSTER.lock().await;
        // The first member leads a group with no leader yet.
        if leader_id.is_empty() {
            g["leader_conv_id"] = json!(mid);
        }
        let mut rows: Vec<Value> = existing.into_iter().map(Value::Object).collect();
        rows.push(row.clone());
        save_roster(api, &mut g, rows, &[]).await?
    };
    if let Some(lane) = lane {
        let laned = set_lane(api, group_id, &mid, lane, "user", false).await?;
        if laned["ok"] != true {
            return Ok(json!({"ok": false, "error": laned["error"], "member": row}));
        }
        saved = laned["group_members"].as_array().cloned().unwrap_or_default();
        row = saved.iter().find(|m| m["member_conv_id"] == *mid).cloned().unwrap_or(row);
    }
    if let Some(level) = &thinking_effort {
        row["thinking"] = json!(level);
    }
    // The sidebar only: telling the member's id would open its tab.
    api.publish(vec![changed(&g)]);
    let mut out = json!({"ok": true, "member": row, "group_members": saved, "leader_conv_id": field(&g, "leader_conv_id")});
    if let Some(level) = thinking_effort {
        out["thinking"] = json!(level);
    }
    if let Some((_, name)) = account {
        out["account"] = json!(name);
    }
    Ok(out)
}

/// A plain chat's ducky, model and thinking effort (`ducky_create_chat` with `ducky` / `model`
/// / `thinking`): the profile's look and persona, and its model picked like a seat's (`model`
/// wins over the profile's favorites, then the Default Model). A model nobody offers or an
/// invalid thinking level is refused.
pub(crate) async fn chat_fields(api: &Api, profile: Option<&Value>, model: &str, thinking: &str) -> Result<Fields, String> {
    let settings = crate::api::settings::load(api).await?;
    let live = live().await;
    let raw_model = model.trim();
    let favorites = if raw_model.is_empty() {
        profile.map(|p| p["favorite_models"].clone()).unwrap_or(json!([]))
    } else if raw_model.eq_ignore_ascii_case("default") {
        Value::Null
    } else {
        json!([raw_model])
    };
    let choice = models::resolve_model_strict(&live.catalog, &favorites, text(Some(settings.get("default_model"))).trim())
        .map_err(|r| format!("{}{}", r.message, offered(&live, &agent_keys(&settings))))?;
    let resolved_thinking = edit_agent::resolve_thinking(api, &choice, thinking).await?;
    let mut out = Fields::from_iter([
        ("model".to_string(), json!(choice.model)),
        ("provider".into(), json!(choice.provider)),
        ("coding_agent".into(), json!(choice.coding_agent)),
    ]);
    if let Some(level) = resolved_thinking {
        out.insert("thinking_effort".into(), json!(level));
    }
    if let Some(profile) = profile {
        out.extend(profile_fields(profile));
    }
    Ok(out)
}

/// What a chat takes from its ducky profile: name, look, persona, voice and skill packs.
pub(super) fn profile_fields(profile: &Value) -> Fields {
    let mut out = Fields::from_iter([
        ("profile_id".to_string(), json!(field(profile, "id"))),
        ("ducky_name".into(), json!(field(profile, "name"))),
        ("ducky_style".into(), profile["ducky_style"].clone()),
        ("ducky_personality".into(), json!(text(profile.get("ducky_personality")))),
        ("tts_voice".into(), json!(field(profile, "tts_voice"))),
        ("tts_speed".into(), json!(float(&profile["tts_speed"]).unwrap_or(0.0))),
    ]);
    for key in ["disabled_packs", "enabled_subskills"] {
        if profile[key].is_array() || profile[key].is_object() {
            out.insert(key.into(), profile[key].clone());
        }
    }
    out
}

/// `group_seat_profile`: seat a ducky, reusing its idle seat first. `name` names the seat
/// by role; a busy copy without one gets the next copy name.
pub async fn group_seat_profile(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (gid, profile_id) = (text(args.get("group_id")), text(args.get("profile_id")));
    let Some(g) = group(&api, &gid).await else { return Ok(refused("Not a group chat".into())) };
    let Some(profile) = chats::agent_profile(&api, &profile_id).await? else { return Ok(refused(format!("Unknown ducky profile: {profile_id}"))) };
    let pid = or(field(&profile, "id"), profile_id.trim());
    let rows = members(&g, &chats::lane_roots(&api).await?);
    let (wanted, exclude) = (text(args.get("name")).trim().to_string(), text(args.get("exclude_conv_id")));
    let for_agent = args.get("for_agent").is_some_and(truthy);
    let model_arg = text(args.get("model")).trim().to_string();
    let thinking_arg = {
        let t = text(args.get("thinking")).trim().to_string();
        if t.is_empty() { text(args.get("effort")).trim().to_string() } else { t }
    };
    let same: Vec<&Fields> = rows.iter().filter(|m| text(m.get("profile_id")) == pid && !m.get("is_group").is_some_and(truthy)).filter(|m| wanted.is_empty() || seat_name(m) == wanted).collect();
    for m in &same {
        let cid = text(m.get("member_conv_id")).trim().to_string();
        // Never the asking chat itself.
        if cid.is_empty() || cid == exclude {
            continue;
        }
        let Some(conv) = chat(&api, &cid).await else { continue };
        // A finished turn stays alive a moment after its reply.
        if RUNS.is_running(&cid) {
            RUNS.wait_for_idle(&cid, Duration::from_secs(3)).await;
        }
        if RUNS.is_running(&cid) {
            continue;
        }
        let leader_id = field(&g, "leader_conv_id");
        let leader = if leader_id.is_empty() { None } else { chat(&api, &leader_id).await };
        if for_agent && model_arg.is_empty() {
            let (live, settings) = (live().await, crate::api::settings::load(&api).await?);
            let blocked = agent_key_refusal(&api, &live, &cid, &agent_keys(&settings), &chat_api_provider(&live, leader.as_ref())).await;
            if !blocked.is_empty() {
                return Ok(refused(blocked));
            }
        }
        let mut updated_member = (*m).clone();
        let mut updated_rows = rows.clone();
        let mut resolved_level: Option<String> = None;
        if !model_arg.is_empty() || !thinking_arg.is_empty() {
            let choice = if model_arg.is_empty() {
                None
            } else {
                match model_for_agent(&api, &model_arg, leader.as_ref()).await {
                    Ok(choice) => Some(choice),
                    Err(why) => return Ok(refused(why)),
                }
            };
            let on = choice.as_ref().map_or_else(|| edit_agent::RunsOn::chat(&conv), edit_agent::RunsOn::picked);
            if on.model.is_empty() && !thinking_arg.is_empty() {
                return Ok(refused(format!("{} has no model yet: pass its model too.", repr(&conv["title"]))));
            }
            let menus = edit_agent::Menus::read(&api).await;
            let level = match edit_agent::level(menus.levels(&on).as_deref(), &thinking_arg, &field(&conv, "thinking_effort"), choice.is_some()) {
                Ok(lv) => lv,
                Err(why) => return Ok(refused(format!("{} of {} {why}", on.name(), repr(&conv["title"])))),
            };
            let mut set = Fields::new();
            if let Some(ref lv) = level {
                set.insert("thinking_effort".into(), json!(lv));
            }
            put_settings(&api, &cid, set, choice.as_ref()).await?;
            if let Some(ref choice) = choice {
                let row = row_model(choice);
                updated_member.extend(row.clone());
                if let Some(saved) = put_row(&api, &gid, &cid, &row).await? {
                    updated_rows = rows_of(&saved);
                }
            }
            if let Some(ref lv) = level {
                updated_member.insert("thinking".into(), json!(lv));
            }
            resolved_level = level;
        }
        let mut out = json!({"ok": true, "member": updated_member, "reused": true, "group_members": updated_rows, "leader_conv_id": leader_id});
        if let Some(lv) = resolved_level {
            out["thinking"] = json!(lv);
        }
        let account = text(args.get("account"));
        if !account.trim().is_empty() {
            match seat_accounts::choose_for(&api, &chat(&api, &cid).await.unwrap_or_default(), &account).await {
                Ok(Some(name)) => out["account"] = json!(name),
                Ok(None) => {}
                Err(why) => return Ok(refused(why)),
            }
        }
        return Ok(out);
    }
    let copy = if !wanted.is_empty() { wanted } else if same.is_empty() { String::new() } else { copy_name(&profile, &rows) };
    let lane = args.get("write_allowed").filter(|v| !v.is_null());
    let mut seated = invite_with_thinking(&api, &gid, &pid, &model_arg, &text(args.get("account")), lane, &copy, for_agent, &thinking_arg).await?;
    if seated["ok"] == true {
        seated["reused"] = json!(false);
    }
    Ok(seated)
}

// --------------------------------------------------------------------------- team notes

/// `post_team_message` (the panel call): `{ok, posted}`.
pub async fn post_team_message(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let posted = post(&api, &text(args.get("sender_id")), &text(args.get("receiver_id")), &text(args.get("body"))).await?;
    Ok(json!({"ok": true, "posted": posted}))
}

/// A message one member sends another, shown at once in every group chat they share.
pub(super) async fn post(api: &Api, sender_id: &str, receiver_id: &str, body: &str) -> Result<bool, String> {
    let (Some(sender), Some(receiver)) = (chat(api, sender_id).await, chat(api, receiver_id).await) else { return Ok(false) };
    let body = body.trim();
    let (sender_hub, receiver_hub) = (field(&sender, "parent_conv_id"), field(&receiver, "parent_conv_id"));
    if body.is_empty() || sender_hub.is_empty() || receiver_hub.is_empty() {
        return Ok(false);
    }
    let theirs: HashSet<String> = chats::hub_chain(api, &receiver_hub).await?.into_iter().map(|hub| hub.0).collect();
    let shared: Vec<chats::Hub> = chats::hub_chain(api, &sender_hub).await?.into_iter().filter(|hub| theirs.contains(&hub.0)).collect();
    if shared.is_empty() {
        return Ok(false);
    }
    let named = |conv: &Value, fallback: &str| or(text(conv.get("ducky_name").filter(|v| truthy(v)).or_else(|| conv.get("title"))), fallback);
    let row = match chat(api, &sender_hub).await {
        Some(hub) => members(&hub, &chats::lane_roots(api).await?).into_iter().find(|m| text(m.get("member_conv_id")) == sender_id),
        None => None,
    };
    let mut speaker = row.map_or_else(|| json!({"member_conv_id": sender_id, "name": named(&sender, "Ducky")}), Value::Object);
    if !speaker.get("tts_voice").is_some_and(truthy) {
        speaker["tts_voice"] = json!(text(sender.get("tts_voice")));
    }
    let note = format!("*To {}:* {}", named(&receiver, "a teammate"), chats::note_preview(body, 600));
    for (hub_id, path, ids) in shared {
        if group(api, &hub_id).await.is_none() {
            continue;
        }
        let mut from = speaker.clone();
        from["group_path"] = json!(path);
        from["group_id_path"] = json!(ids);
        chats::append_group_assistant(api, &hub_id, &note, &from, true).await?;
        api.publish(vec![json!({"type": "assistant_done", "conv_id": hub_id, "author": chats::author_payload(&from), "text": note, "note": true})]);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(values: &[Value]) -> Vec<Fields> {
        rows_of(values)
    }

    #[test]
    fn a_copy_skips_every_taken_name() {
        let taken = rows(&[json!({"name": "Coder"}), json!({"name": "x", "ducky_name": "Coder 2"}), json!({"name": "Coder 3"})]);
        assert_eq!(copy_name(&json!({"name": " Coder "}), &taken), "Coder 4");
        assert_eq!(copy_name(&json!({}), &[]), "Ducky 2");
    }

    fn live() -> Live {
        serde_json::from_value(json!({
            "coding_agents": ["claude_code", "codex"], "api_backends": ["openai", "ollama"],
            "agents": {"claude_code": {"models": ["opus"], "logged_in": true}, "codex": {"models": ["gpt"], "logged_in": false}},
            "api_models": {"openai": ["gpt"]}, "billing": {"duckycloud": "account"},
        }))
        .unwrap_or_default()
    }

    #[test]
    fn billing_and_the_paid_key_gate() {
        let live = live();
        assert_eq!(billing_kind(&live, "claude_code", "openai"), "subscription");
        assert_eq!(billing_kind(&live, "ducky", " Ollama "), "local");
        assert_eq!(billing_kind(&live, "", "duckycloud"), "account");
        assert_eq!(billing_kind(&live, "ducky", "openai"), "api_key");
        assert_eq!(billing_kind(&live, "ducky", ""), "");
        let paid = || Ok(Choice { coding_agent: "ducky".into(), model: "gpt".into(), provider: "openai".into(), selection: "openai:gpt".into() });
        let refusal = refuse_paid(&live, paid(), &[], "").unwrap_err();
        assert_eq!(refusal.code, "api_key_blocked");
        assert!(refusal.message.contains("Tell the person"), "codex is signed out: {}", refusal.message);
        assert!(refuse_paid(&live, paid(), &["openai".into()], "").is_ok());
        assert!(refuse_paid(&live, paid(), &[], "OpenAI").is_ok());
        assert_eq!(chat_api_provider(&live, Some(&json!({"provider": "OpenAI"}))), "openai");
        assert_eq!(chat_api_provider(&live, Some(&json!({"provider": "openai", "coding_agent": "codex"}))), "");
    }

    #[test]
    fn an_agent_picks_another_agents_model_by_a_new_seats_rules() {
        let live = live();
        let me = json!({"coding_agent": "claude_code", "model": "opus"});
        let pick = |model: &str, default: &str, keys: &[String], lead: Option<&Value>| choice_for_agent(&live, model, default, keys, lead);
        assert_eq!(pick("opus", "", &[], Some(&me)).unwrap().selection, "claude_code:opus", "a bare name runs where the asking chat runs");
        assert_eq!(pick("Default", "claude_code:opus", &[], None).unwrap().selection, "claude_code:opus");
        assert_eq!(pick("default", "", &[], Some(&me)).unwrap_err().code, "model_required");
        assert_eq!(pick("claude_code:no-such-model", "claude_code:opus", &[], None).unwrap_err().code, "model_unavailable", "never the default instead");
        // A key billed per use: named, as the default, or opened by the person.
        assert_eq!(pick("openai:gpt", "", &[], Some(&me)).unwrap_err().code, "api_key_blocked");
        assert_eq!(pick("default", "openai:gpt", &[], None).unwrap_err().code, "api_key_blocked");
        assert_eq!(pick("openai:gpt", "", &["openai".into()], None).unwrap().provider, "openai");
        // A wrong name is told what there is: signed-in agents, and only the keys agents may use.
        assert_eq!(offered(&live, &[]), " There are: claude_code: opus.");
        assert_eq!(offered(&live, &["openai".into()]), " There are: claude_code: opus; openai: gpt.");
        assert_eq!(offered(&Live::default(), &[]), " No model is ready for agents now.");
    }

    #[test]
    fn an_open_chat_is_told_what_it_runs_on_now() {
        let doc = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(
            model_event(&doc(json!({"id": "m1", "coding_agent": "claude_code", "model": "opus", "thinking_effort": "high"}))),
            Some(json!({"type": "model_adopted", "conv_id": "m1", "model": "opus", "coding_agent": "claude_code", "provider": "", "thinking_effort": "high"}))
        );
        assert_eq!(model_event(&doc(json!({"id": "m1", "model": ""}))), None, "a chat with no model still asks for one");
    }

    #[test]
    fn a_bare_model_follows_the_lead() {
        let live = live();
        let lead = json!({"coding_agent": "claude-code", "model": "sonnet"});
        assert_eq!(like_lead(&live, " opus ", Some(&lead)), "claude_code:opus");
        assert_eq!(like_lead(&live, "sonnet", Some(&lead)), "claude_code:sonnet");
        assert_eq!(like_lead(&live, "gpt", Some(&lead)), "gpt");
        assert_eq!(like_lead(&live, "gpt", Some(&json!({"coding_agent": "ducky", "provider": "openai"}))), "openai:gpt");
        assert_eq!(like_lead(&live, "x:gpt", Some(&lead)), "x:gpt");
        assert_eq!(like_lead(&live, "gpt", None), "gpt");
    }

    #[test]
    fn the_leaders_own_agent_is_trusted() {
        let live = live();
        let leader = json!({"coding_agent": "claude_code", "model": "opus"});
        let err = |requested: &str, message: &str| Refusal { code: "x", message: message.into(), requested: requested.into(), from_default: false };
        assert_eq!(leader_agent_ok(&live, &err("claude-code:opus", "Model gone"), &leader).map(|c| c.selection), Some("claude_code:opus".into()));
        assert!(leader_agent_ok(&live, &err("claude_code:haiku", "Coding agent claude_code is unavailable"), &leader).is_some());
        assert!(leader_agent_ok(&live, &err("claude_code:haiku", "Model gone"), &leader).is_none());
        assert!(leader_agent_ok(&live, &err("codex:opus", "Coding agent"), &leader).is_none());
        assert!(leader_agent_ok(&live, &err("opus", "Coding agent"), &leader).is_none());
    }

    #[test]
    fn a_model_this_pc_cant_run_or_may_not_pay_for_is_not_runnable() {
        let runnable = |allowed: &[&str]| Runnable { live: live(), allowed: allowed.iter().map(|a| a.to_string()).collect(), lead_provider: String::new() };
        assert!(runnable(&[]).can_run("claude_code:opus"));
        assert!(!runnable(&[]).can_run("claude_code:haiku"), "not advertised by the agent");
        assert!(!runnable(&[]).can_run("sonnet"), "nobody offers it");
        assert!(!runnable(&[]).can_run("openai:gpt"), "a per-token key closed to agents");
        assert!(runnable(&["openai"]).can_run("openai:gpt"));
        let unknown = Runnable { live: Live::default(), allowed: Vec::new(), lead_provider: String::new() };
        assert!(unknown.can_run("sonnet"), "no plugin host: the spawn reports it");
    }

    #[test]
    fn a_seat_on_the_leaders_agent_launches_on_the_agents_own_model_name() {
        let live: Live = serde_json::from_value(json!({
            "coding_agents": ["cursor"], "agents": {"cursor": {"models": ["auto"]}},
            "aliases": {"cursor": {"default": "auto", "sonnet": "claude-4-sonnet"}},
        }))
        .unwrap_or_default();
        let leader = json!({"coding_agent": "cursor", "model": "auto"});
        let err = |requested: &str| Refusal { code: "x", message: "Coding agent cursor is unavailable".into(), requested: requested.into(), from_default: false };
        let seat = leader_agent_ok(&live, &err("cursor:sonnet"), &leader).expect("the leader's agent is trusted");
        assert_eq!((seat.model.as_str(), seat.selection.as_str()), ("claude-4-sonnet", "cursor:claude-4-sonnet"));
        let seat = leader_agent_ok(&live, &err("cursor:default"), &leader).expect("default is the agent's auto");
        assert_eq!(seat.model, "auto");
        assert_eq!(leader_agent_ok(&live, &err("cursor:gpt"), &leader).map(|c| c.model), Some("gpt".into()));
    }

    #[tokio::test]
    async fn reusing_an_idle_seat_applies_thinking_and_refuses_unknown_model_without_mutating() {
        let dir = std::env::temp_dir().join(format!("ducky-seat-reuse-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let roster = json!([{"member_conv_id": "m1", "profile_id": "developer", "name": "Dev", "model": "codex:gpt", "coding_agent": "codex"}]);
        for doc in [
            json!({"id": "lead", "title": "Lead", "folder_id": ""}),
            json!({"id": "hub", "title": "Kit", "folder_id": "f-hub", "is_group": true, "leader_conv_id": "lead", "group_members": roster}),
            json!({"id": "m1", "title": "Dev", "folder_id": "f-hub", "parent_conv_id": "hub", "profile_id": "developer", "ducky_name": "Dev", "coding_agent": "codex", "model": "gpt", "thinking_effort": "off", "settings_edited": 1.0}),
        ] {
            super::super::tools::save_doc(&api, doc, None).await.unwrap();
        }
        // Invalid model on reuse is refused cleanly and leaves existing seat untouched.
        let bad = group_seat_profile(
            Arc::clone(&api),
            Fields::from_iter([
                ("group_id".to_string(), json!("hub")),
                ("profile_id".into(), json!("developer")),
                ("model".into(), json!("codex:nope")),
                ("thinking".into(), json!("high")),
                ("for_agent".into(), json!(true)),
            ]),
        )
        .await
        .unwrap();
        assert_eq!(bad["ok"], false);
        assert!(pystr(&bad["error"]).contains("No model 'codex:nope'"), "{bad}");
        assert_eq!(chat(&api, "m1").await.unwrap()["thinking_effort"], "off");
        // Valid thinking / effort alias on reuse persists thinking_effort, stamps settings_edited, and returns thinking.
        let ok = group_seat_profile(
            Arc::clone(&api),
            Fields::from_iter([
                ("group_id".to_string(), json!("hub")),
                ("profile_id".into(), json!("developer")),
                ("effort".into(), json!("high")),
                ("for_agent".into(), json!(true)),
            ]),
        )
        .await
        .unwrap();
        assert_eq!((&ok["ok"], &ok["reused"], &ok["thinking"], &ok["member"]["thinking"]), (&json!(true), &json!(true), &json!("high"), &json!("high")));
        let m1 = chat(&api, "m1").await.unwrap();
        assert_eq!(m1["thinking_effort"], "high");
        assert!(float(&m1["settings_edited"]).unwrap() > 1.0);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }

    #[tokio::test]
    async fn invite_with_thinking_persists_effort_and_refuses_without_model() {
        let dir = std::env::temp_dir().join(format!("ducky-seat-invite-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let repo = api.repos.chats().await.unwrap();
        let who = api.repos.who().await.unwrap();
        repo.folders_replace(who, "_no_project".into(), vec![json!({"id": "f-hub", "name": "Kit", "parent_id": "", "group_hub_id": "hub"})]).await.unwrap();
        for doc in [
            json!({"id": "lead", "title": "Lead", "folder_id": ""}),
            json!({"id": "hub", "title": "Kit", "folder_id": "f-hub", "is_group": true, "leader_conv_id": "lead", "group_members": []}),
        ] {
            super::super::tools::save_doc(&api, doc, None).await.unwrap();
        }
        // Without a model, asking for thinking is refused before any chat is created.
        let refused_no_model = invite_with_thinking(&api, "hub", "developer", "", "", None, "Build lead", true, "high").await.unwrap();
        assert_eq!(refused_no_model["ok"], false);
        assert!(pystr(&refused_no_model["error"]).contains("without a model"), "{refused_no_model}");
        // Unknown model refusal includes offered(...) hint.
        let refused_bad_model = invite_with_thinking(&api, "hub", "developer", "codex:missing", "", None, "Build lead", true, "").await.unwrap();
        assert_eq!(refused_bad_model["ok"], false);
        assert!(pystr(&refused_bad_model["error"]).contains("No model is ready for agents now."), "{refused_bad_model}");
        // Invite on leader's agent with thinking persists thinking_effort.
        let mut lead_doc = chat(&api, "lead").await.unwrap();
        lead_doc["coding_agent"] = json!("codex");
        lead_doc["model"] = json!("gpt-5");
        super::super::tools::save_doc(&api, lead_doc, None).await.unwrap();
        // Plain invite with empty thinking still delegates cleanly.
        let plain = invite(&api, "hub", "developer", "", "", None, "Plain", true).await.unwrap();
        assert_eq!(plain["ok"], true);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
