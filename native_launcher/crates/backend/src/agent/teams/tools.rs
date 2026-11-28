//! The team agent tools (`backend/tools/panel/ducky_panel.py`): group rosters, lanes and
//! agent mail, on the team's own panel methods and broker. Register:
//! `agent::teams::tools::tools()`. A tool missing here passes through to Python.
//!
//! Ported: `ducky_group_members`, `ducky_group_get_lanes`, `ducky_group_set_lane`,
//! `ducky_group_set_leader`, `ducky_group_stop`, `ducky_agent_send`, `ducky_agent_inbox`,
//! `ducky_group_create`, `ducky_create_folder`, `ducky_group_add_member`, `ducky_group_invite`,
//! `ducky_team_status`, `ducky_team_lock`, `ducky_agent_list`, `ducky_agent_transcript`,
//! `ducky_agent_stop`, `ducky_append_chat_message`.
//!
//! Still Python's (each a Hand-off):
//! - `ducky_spawn_chat`, `ducky_send_chat_message`, `ducky_recycle_member`, `ducky_swarm_create`:
//!   Hand-off: agent/turn — a chat-runner `turn` for `agents::start_message` (a chat's profile
//!   and model to one turn).
//! - `ducky_finish_team`: Hand-off: files/tick_gate — the lane's commits and dirty files for
//!   the card; Hand-off: terminals — closing the team's terminals.
//! - `ducky_task_handoff`: Hand-off: tasks — the epic task store's `build_handoff_prompt`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{broker, groups, orchestrator, seats, send, Fields};
use crate::agent::plans::store::load_plan;
use crate::agent::plans::team::{chat, team_plan_for};
use crate::agent::turn::agents;
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::bridge::island_host;
use crate::store::chat_messages::Save;
use crate::store::pyjson::{pystr, repr, truthy};
use crate::tools::core::{arg_bool, arg_str, error, text as shown, tool_json};
use crate::tools::{Called, Run};

pub const WORK_ALONE: &str = "Not sent: on a team plan you work your sub plan alone, like a sub-agent, and send no \
messages. Tick your points with ducky_plan_update_node; ticking the last one tells your \
lead. If you need something only another agent or the person can give, end your turn \
with one line: BLOCKED: <what you need>.";

pub const LEAD_USES_PLAN: &str = "Not sent: your members get their work from the plan, not from messages. Add or change their \
points (ducky_plan_add_node / ducky_plan_update_node); Ducky hands the change to the member \
when its current turn ends. To stop one, use ducky_agent_stop. Then end your turn and wait.";

const MAX_MESSAGE_CHARS: usize = 8000;

type Out = Result<Value, String>;

fn app() -> Result<Arc<Api>, String> {
    island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

fn answered(tool: &str, args: &Value, out: Out) -> Value {
    match out {
        Ok(value) => shown(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(tool, message),
    }
}

macro_rules! tool {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, who: Value| -> Called {
            Box::pin(async move {
                let out = $run(&args, &who).await;
                answered($name, &args, out)
            })
        }) as Run)
    };
}

/// The team tools that run here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        tool!("ducky_group_members", group_members),
        tool!("ducky_group_get_lanes", group_get_lanes),
        tool!("ducky_group_set_lane", group_set_lane),
        tool!("ducky_group_set_leader", group_set_leader),
        tool!("ducky_group_stop", group_stop),
        tool!("ducky_agent_send", agent_send),
        tool!("ducky_agent_inbox", agent_inbox),
        tool!("ducky_group_create", group_create),
        tool!("ducky_create_folder", create_folder),
        tool!("ducky_group_add_member", group_add_member),
        tool!("ducky_group_invite", group_invite),
        tool!("ducky_team_status", team_status),
        tool!("ducky_team_lock", team_lock),
        tool!("ducky_agent_list", agent_list),
        tool!("ducky_agent_transcript", agent_transcript),
        tool!("ducky_agent_stop", agent_stop),
        tool!("ducky_append_chat_message", append_chat_message),
    ])
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
}

fn trimmed(args: &Value, name: &str) -> String {
    arg_str(args, name).trim().to_string()
}

/// `if not res.get("ok"): raise ValueError(res.get("error") or "<method> failed")`.
fn ok(method: &str, res: Value) -> Out {
    if res.get("ok").is_some_and(truthy) {
        return Ok(res);
    }
    let said = res.get("error").filter(|e| truthy(e)).map(pystr);
    Err(said.unwrap_or_else(|| format!("{method} failed")))
}

/// The calling chat (`run_identity.resolve_context().conv_id`); "" = the person.
fn caller(who: &Value) -> String {
    arg_str(who, "conv_id").trim().to_string()
}

/// `_resolve_sender`: the explicit id, else the calling chat.
/// ponytail: Python also falls back to the panel's active chat and `DUCKY_CONV_ID`; the
/// identity carries the chat for every call that reaches here.
fn sender(given: &str, who: &Value) -> String {
    let given = given.trim();
    if given.is_empty() { caller(who) } else { given.to_string() }
}

async fn group_members(args: &Value, _who: &Value) -> Out {
    ok("group_members", groups::group_members(app()?, fields([("group_id", json!(trimmed(args, "group_id")))])).await?)
}

async fn group_get_lanes(args: &Value, _who: &Value) -> Out {
    ok("group_get_lanes", super::group_get_lanes(app()?, fields([("group_id", json!(trimmed(args, "group_id")))])).await?)
}

async fn group_stop(args: &Value, _who: &Value) -> Out {
    ok("group_stop", groups::group_stop(app()?, fields([("group_id", json!(trimmed(args, "group_id")))])).await?)
}

async fn group_set_leader(args: &Value, _who: &Value) -> Out {
    let sent = fields([("group_id", json!(trimmed(args, "group_id"))), ("member_conv_id", json!(trimmed(args, "member_conv_id")))]);
    ok("group_set_leader", crate::api::chats::group_set_leader(app()?, sent).await?)
}

/// `_require_lane_authority`: the person, the group's leader or the leader of a group it is
/// nested in. The caller's id ("" = the person).
async fn lane_authority(api: &Arc<Api>, group_id: &str, who: &Value) -> Result<String, String> {
    let me = caller(who);
    if me.is_empty() {
        return Ok(String::new());
    }
    let listed = seats::group_lane_authorities(Arc::clone(api), fields([("group_id", json!(group_id.trim()))])).await?;
    let authorities: Vec<String> = listed.as_array().into_iter().flatten().map(pystr).collect();
    if authorities.contains(&me) {
        return Ok(me);
    }
    let leader = authorities.first().cloned().unwrap_or_default();
    let ask = if leader.is_empty() { "This group has no leader yet.".to_string() } else { format!("Ask the leader (chat {leader}) in the group chat.") };
    Err(format!("Only the group leader (or the user) can set write lanes. {ask}"))
}

async fn group_set_lane(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let group_id = trimmed(args, "group_id");
    let me = lane_authority(&api, &group_id, who).await?;
    let sent = fields([
        ("group_id", json!(group_id)),
        ("member_conv_id", json!(trimmed(args, "member_conv_id"))),
        ("write_allowed", args.get("write_allowed").cloned().unwrap_or(Value::Null)),
        ("force", json!(arg_bool(args, "force"))),
        ("set_by", json!(if me.is_empty() { "user".to_string() } else { me })),
    ]);
    ok("group_set_member_lane", seats::group_set_member_lane(api, sent).await?)
}

/// `_truncate_text`.
fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    format!("{}…", text.chars().take(limit - 1).collect::<String>())
}

/// `_owed_reply`: the request `target` still waits for `me` to answer ("" when none).
async fn owed_reply(api: &Api, me: &str, target: &str) -> String {
    let Ok(mail) = broker::shared(api).await else { return String::new() };
    let threads = mail.open_threads_for(me).await;
    threads.iter().map(broker::Thread::to_json).find(|t| pystr(&t["sender_conv_id"]) == target).map(|t| pystr(&t["response_id"])).unwrap_or_default()
}

/// `_works_alone`: a member on its lead's plan sends nothing new.
async fn works_alone(api: &Api, teams: &orchestrator::Teams, me: &str, target: &str, root: &str) -> bool {
    !teams.leads_receiver(me, target) && team_plan_for(api, me, root).await.ok().flatten().is_some()
}

/// `_lead_uses_plan`: a lead whose plan gives this member work changes the plan instead.
async fn lead_uses_plan(api: &Api, teams: &orchestrator::Teams, me: &str, target: &str, root: &str) -> bool {
    if !teams.leads_receiver(me, target) {
        return false;
    }
    let Ok(Some(team)) = team_plan_for(api, target, root).await else { return false };
    pystr(&team["chat_id"]) == me && load_plan(api, me, root).await.ok().flatten().is_some()
}

async fn agent_send(args: &Value, who: &Value) -> Out {
    let text = truncate(arg_str(args, "message").trim(), MAX_MESSAGE_CHARS);
    if text.is_empty() {
        return Err("message must not be empty".into());
    }
    let me = sender(&arg_str(args, "sender"), who);
    if me.is_empty() {
        return Err("sender chat id required — pass sender=\"<your chat id>\" (it is in your system prompt).".into());
    }
    let api = app()?;
    let target = trimmed(args, "to");
    let Some(target_conv) = chat(&api, &target).await else {
        return Err(format!("Receiver chat not found: {}. Call ducky_agent_list first.", repr(&json!(arg_str(args, "to")))));
    };
    if pystr(&target_conv["folder_id"]).trim() == "archive" {
        return Err("Receiver is archived and cannot be used as an agent. Choose an active ducky.".into());
    }
    if target == me {
        return Err("cannot send an agent message to yourself".into());
    }
    // `_project_root()`: the open island.
    let root = crate::api::settings::load(&api).await.map(|st| pystr(st.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    let expect_reply = args.get("expect_reply").filter(|v| !v.is_null());
    let mut reply_to = trimmed(args, "response_id");
    if reply_to.is_empty() && expect_reply.is_none() {
        reply_to = owed_reply(&api, &me, &target).await;
    }
    let teams = orchestrator::load(&api).await;
    if reply_to.is_empty() && works_alone(&api, &teams, &me, &target, &root).await {
        return Ok(json!({"status": "not_sent", "sender": me, "reason": WORK_ALONE}));
    }
    if reply_to.is_empty() && lead_uses_plan(&api, &teams, &me, &target, &root).await {
        return Ok(json!({"status": "not_sent", "sender": me, "reason": LEAD_USES_PLAN}));
    }
    let expects = match expect_reply {
        Some(flag) => truthy(flag),
        // A lead's assignment needs no answer: the member reports when the work is done.
        None if reply_to.is_empty() => !teams.leads_receiver(&me, &target),
        None => false,
    };
    let outcome = send(&api, &me, &target, &text, expects, &reply_to).await?;
    let status = if outcome.get("not_sent").is_some_and(truthy) { "not_sent" } else { "sent" };
    let mut out = fields([("status", json!(status)), ("sender", json!(me))]);
    if let Value::Object(rest) = outcome {
        out.extend(rest);
    }
    Ok(Value::Object(out))
}

async fn agent_inbox(args: &Value, who: &Value) -> Out {
    let me = sender(&arg_str(args, "conv_id"), who);
    if me.is_empty() {
        return Err("conv_id required — pass your own chat id.".into());
    }
    let messages = broker::shared(&app()?).await?.read_inbox(&me).await;
    Ok(json!({"conv_id": me, "messages": messages}))
}

// --------------------------------------------------------------------------- groups

/// A stored text field, trimmed ("" for none).
fn field(v: &Value, name: &str) -> String {
    v.get(name).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

fn err(e: impl ToString) -> String {
    e.to_string()
}

async fn folder_rows(api: &Arc<Api>) -> Result<Vec<Value>, String> {
    Ok(crate::api::chats::list_folders(Arc::clone(api), Fields::new()).await?.as_array().cloned().unwrap_or_default())
}

/// Save a chat's document (`save_conversation`); `appended` writes `messages[from..]` too.
async fn save_doc(api: &Api, doc: Value, appended: Option<(Vec<Value>, i64)>) -> Result<(), String> {
    let repo = api.repos.chats().await.map_err(err)?;
    let who = api.repos.who().await.map_err(err)?;
    let project_id = repo.conv_project_id(who.id.clone(), field(&doc, "id")).await.map_err(err)?.unwrap_or_else(|| "_no_project".into());
    let mut doc = doc.as_object().cloned().unwrap_or_default();
    doc.remove("messages");
    doc.insert("updated".into(), json!(crate::store::now()));
    let (messages, dirty_from) = appended.map_or((None, None), |(all, from)| (Some(all), Some(from)));
    let save = Save { project_id, doc, messages, dirty_from, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    repo.conv_save(who, save).await.map_err(err)?;
    Ok(())
}

/// `_caller_own_group`: the group hub this chat belongs to, or "".
async fn own_group(api: &Api, me: &str) -> String {
    let Some(conv) = chat(api, me).await.filter(|_| !me.is_empty()) else { return String::new() };
    if truthy(&conv["is_group"]) {
        return me.to_string();
    }
    let parent = field(&conv, "parent_conv_id");
    match chat(api, &parent).await.filter(|_| !parent.is_empty()) {
        Some(p) if truthy(&p["is_group"]) => parent,
        _ => String::new(),
    }
}

/// `_group_folder_of`: the folder a group hub owns, or "".
fn group_folder_of(hub: &str, folders: &[Value]) -> String {
    folders.iter().find(|f| !hub.is_empty() && field(f, "group_hub_id") == hub).map(|f| field(f, "id")).unwrap_or_default()
}

/// `_folder_inside`: `folder` is `outer` or nested somewhere under it.
fn folder_inside(folder: &str, outer: &str, folders: &[Value]) -> bool {
    let mut seen = std::collections::HashSet::new();
    let mut cur = folder.to_string();
    while !cur.is_empty() && seen.insert(cur.clone()) {
        if cur == outer {
            return true;
        }
        cur = folders.iter().find(|f| field(f, "id") == cur).map(|f| field(f, "parent_id")).unwrap_or_default();
    }
    false
}

/// `_caller_team`: the group the caller belongs to, else a group it leads.
async fn caller_team(api: &Api, me: &str, folders: &[Value]) -> String {
    let own = own_group(api, me).await;
    if !own.is_empty() || me.is_empty() {
        return own;
    }
    for hub in folders.iter().map(|f| field(f, "group_hub_id")).filter(|h| !h.is_empty()) {
        if chat(api, &hub).await.is_some_and(|h| field(&h, "leader_conv_id") == me) {
            return hub;
        }
    }
    String::new()
}

/// `_spawn_parent_folder`: an agent's new group goes in its own group's folder; a named
/// folder outside it is refused.
async fn spawn_parent_folder(api: &Arc<Api>, me: &str, parent: &str) -> Result<String, String> {
    if me.is_empty() {
        return Ok(parent.to_string());
    }
    let folders = folder_rows(api).await?;
    let team = caller_team(api, me, &folders).await;
    let team_folder = group_folder_of(&team, &folders);
    if team_folder.is_empty() {
        return Ok(parent.to_string());
    }
    if parent.is_empty() {
        return Ok(team_folder);
    }
    if !folder_inside(parent, &team_folder, &folders) {
        return Err(format!("Spawn inside your own group: {team_folder}"));
    }
    Ok(parent.to_string())
}

async fn made_in(args: &Value, who: &Value, parent_key: &str) -> Out {
    let api = app()?;
    let parent = spawn_parent_folder(&api, &caller(who), &trimmed(args, parent_key)).await?;
    let name = trimmed(args, "name");
    let name = if name.is_empty() { "Group".to_string() } else { name };
    // Agent-made groups never open a tab: a swarm makes many at once.
    let sent = fields([("name", json!(name)), ("folder_id", json!(parent)), ("open_tab", json!(false))]);
    crate::api::chats::group_find_or_create(api, sent).await
}

async fn group_create(args: &Value, who: &Value) -> Out {
    made_in(args, who, "parent_folder_id").await
}

async fn create_folder(args: &Value, who: &Value) -> Out {
    made_in(args, who, "parent_id").await
}

async fn group_add_member(args: &Value, _who: &Value) -> Out {
    let sent = fields([
        ("group_id", json!(trimmed(args, "group_id"))),
        ("conv_id", json!(trimmed(args, "conv_id"))),
        ("as_leader", json!(arg_bool(args, "as_leader"))),
        ("move_folder", args.get("move_folder").filter(|v| !v.is_null()).cloned().unwrap_or(json!(true))),
    ]);
    ok("group_add_member", crate::api::chats::group_add_member(app()?, sent).await?)
}

/// `_resolve_group_hub_id(group_id)`: a hub, a member's group, or a group folder's hub;
/// None when the id names none of those (the invite then passes it on as given).
async fn resolve_hub(api: &Arc<Api>, gid: &str) -> Option<String> {
    let hub = chat(api, gid).await;
    if let Some(hub) = &hub {
        if truthy(&hub["is_group"]) {
            return Some(gid.to_string());
        }
        let parent = field(hub, "parent_conv_id");
        if !parent.is_empty() && chat(api, &parent).await.is_some_and(|p| truthy(&p["is_group"])) {
            return Some(parent);
        }
        return None;
    }
    if gid == "default" {
        return Some(String::new());
    }
    let folders = folder_rows(api).await.ok()?;
    folders.iter().find(|f| field(f, "id") == gid).map(|f| field(f, "group_hub_id")).filter(|h| !h.is_empty())
}

/// `_lead_if_leaderless`: the chat seating a member into a group with no leader leads it.
async fn lead_if_leaderless(api: &Api, hub: &str, me: &str) -> Result<(), String> {
    if me.is_empty() || me == hub {
        return Ok(());
    }
    match chat(api, hub).await {
        Some(mut doc) if field(&doc, "leader_conv_id").is_empty() => {
            doc["leader_conv_id"] = json!(me);
            save_doc(api, doc, None).await
        }
        _ => Ok(()),
    }
}

/// `_seat_leads`: the new member leads the group; `force` replaces a leader.
async fn seat_leads(api: &Api, hub: &str, member: &str, force: bool) -> Result<(), String> {
    let Some(mut doc) = chat(api, hub).await.filter(|_| !member.is_empty()) else { return Ok(()) };
    let current = field(&doc, "leader_conv_id");
    if current == member || (!current.is_empty() && !force) {
        return Ok(());
    }
    doc["leader_conv_id"] = json!(member);
    save_doc(api, doc, None).await
}

/// `context_limit.parse_tokens`: "200k" → 200000, "1.5m" → 1500000, "200,000"; 0 when unreadable.
fn parse_tokens(value: &str) -> i64 {
    let low = value.trim().to_lowercase();
    let (digits, scale) = if let Some(rest) = low.strip_suffix('k') {
        (rest, 1_000.0)
    } else if let Some(rest) = low.strip_suffix('m') {
        (rest, 1_000_000.0)
    } else {
        (low.as_str(), 1.0)
    };
    let digits = digits.trim_end();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',') {
        return 0;
    }
    digits.replace(',', "").parse::<f64>().map_or(0, |n| ((n * scale) as i64).max(0))
}

/// `_store_context_limit` (`set_chat_limit`): the member's own context limit.
async fn store_context_limit(api: &Api, conv_id: &str, value: &str) -> Result<(), String> {
    if conv_id.is_empty() || value.trim().is_empty() {
        return Ok(());
    }
    let Some(mut doc) = chat(api, conv_id).await else { return Err(format!("Conversation not found: {}", repr(&json!(conv_id)))) };
    doc["context_limit_tokens"] = json!(parse_tokens(value));
    save_doc(api, doc, None).await
}

/// `_resolve_ducky_profile`: by profile id, else by its unique case-insensitive name.
/// Duplicate names are refused: never guess which of two same-named duckies.
async fn resolve_ducky_profile(api: &Api, ducky: &str) -> Result<Option<Value>, String> {
    let key = ducky.trim();
    if key.is_empty() {
        return Ok(None);
    }
    if let Some(profile) = crate::api::chats::for_teams::agent_profile(api, key).await?.filter(truthy) {
        return Ok(Some(profile));
    }
    let low = key.to_lowercase();
    let mut matches: Vec<Value> = crate::api::chats::for_teams::list_agent_profiles_available(api).await?;
    matches.retain(|p| field(p, "name").to_lowercase() == low);
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => {
            let ids: Vec<String> = matches.iter().map(|m| repr(&json!(pystr(&m["id"])))).collect();
            Err(format!(
                "Multiple duckies named {} (ids: {}). Pass the profile id from ducky_list_duckies — names are not unique.",
                repr(&json!(ducky)),
                ids.join(", ")
            ))
        }
    }
}

async fn group_invite(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let ducky = arg_str(args, "ducky");
    let Some(profile) = resolve_ducky_profile(&api, &ducky).await? else {
        return Err(format!("No ducky named {}. Call ducky_list_duckies to see available duckies.", repr(&json!(ducky))));
    };
    let pid = Some(field(&profile, "id")).filter(|id| !id.is_empty()).unwrap_or_else(|| ducky.trim().to_string());
    let given = trimmed(args, "group_id");
    let gid = match resolve_hub(&api, &given).await {
        Some(hub) if !hub.is_empty() => hub,
        _ => given,
    };
    let me = caller(who);
    let name = trimmed(args, "name");
    let as_leader = arg_bool(args, "as_leader");
    let lead_seat = as_leader || name.to_lowercase().starts_with("lead:");
    if !lead_seat {
        lead_if_leaderless(&api, &gid, &me).await?;
    }
    let lane = args.get("write_allowed").filter(|v| !v.is_null()).cloned();
    if lane.is_some() {
        lane_authority(&api, &gid, who).await?;
    }
    let sent = fields([
        ("group_id", json!(gid)),
        ("profile_id", json!(pid)),
        ("model", json!(trimmed(args, "model"))),
        ("write_allowed", lane.unwrap_or(Value::Null)),
        ("name", json!(name)),
        ("for_agent", json!(true)),
    ]);
    let res = ok("group_invite", seats::group_invite(Arc::clone(&api), sent).await?)?;
    let member = field(&res["member"], "member_conv_id");
    if lead_seat {
        seat_leads(&api, &gid, &member, as_leader).await?;
    }
    store_context_limit(&api, &member, &arg_str(args, "context_limit")).await?;
    Ok(res)
}

// --------------------------------------------------------------------------- plugin teams

/// The plugin tools answer their errors, never raise.
fn answered_anyway(out: Result<Value, String>) -> Out {
    Ok(out.unwrap_or_else(|e| json!({"ok": false, "error": e})))
}

async fn team_status(args: &Value, _who: &Value) -> Out {
    answered_anyway(crate::plugins::panel_methods::team_status(app()?, &arg_str(args, "plugin")).await)
}

async fn team_lock(args: &Value, _who: &Value) -> Out {
    let action = Some(arg_str(args, "action")).filter(|a| !a.is_empty()).unwrap_or_else(|| "acquire".into());
    answered_anyway(crate::plugins::panel_methods::team_lock(app()?, &arg_str(args, "plugin"), &arg_str(args, "unit"), &action).await)
}

// --------------------------------------------------------------------------- agents

async fn agent_list(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let me = sender(&arg_str(args, "sender"), who);
    let repo = api.repos.chats().await.map_err(err)?;
    let account = api.repos.who().await.map_err(err)?;
    // ponytail: every chat with its messages, for `message_count`, as Python loads them.
    let every = repo.conv_list(account, "_no_project".into(), true).await.map_err(err)?;
    let store = api.repos.store().await.map_err(err)?;
    let cards = crate::terminals::manager::MANAGER.pending_cards();
    let live = |id: &str| every.iter().find(|c| field(c, "id") == id && field(c, "folder_id") != "archive");
    let mut rows: Vec<Value> = Vec::new();
    for conv in every.iter().filter(|c| field(c, "folder_id") != "archive") {
        let id = pystr(&conv["id"]);
        let mut parent = field(conv, "parent_conv_id");
        if parent.is_empty() {
            parent = RUNS.parent_of(&id).unwrap_or_default();
        }
        let active = RUNS.is_running(&id);
        let coding_agent = Some(field(conv, "coding_agent")).filter(|a| !a.is_empty()).unwrap_or_else(|| "ducky".into());
        let mut row = fields([("id", json!(id)), ("title", conv["title"].clone()), ("ducky", json!(field(conv, "ducky_name"))), ("coding_agent", json!(coding_agent)), ("active", json!(active))]);
        if active {
            let approval = cards.iter().find(|card| card["conv_id"] == id.as_str() || card["lead_conv_id"] == id.as_str());
            if let Value::Object(state) = agents::agent_state(store, api.repos.data_dir(), &id, approval).await {
                row.extend(state.into_iter().filter(|(k, _)| matches!(k.as_str(), "state" | "since_s" | "detail")));
            }
        }
        let is_member = !parent.is_empty() && every.iter().any(|c| field(c, "id") == parent && truthy(&c["is_group"]));
        let count = conv["messages"].as_array().map_or(0, Vec::len);
        row.extend(fields([
            ("parent_conv_id", json!(parent)),
            ("parent", json!(parent)),
            ("is_self", json!(id == me)),
            ("message_count", json!(count)),
            ("is_group_member", json!(is_member)),
        ]));
        rows.push(Value::Object(row));
    }
    let mine: Vec<Value> = rows
        .iter()
        .filter(|r| !me.is_empty() && truthy(&r["is_group_member"]))
        .filter(|r| r["parent_conv_id"] == me.as_str() || live(&pystr(&r["parent_conv_id"])).is_some_and(|p| field(p, "leader_conv_id") == me))
        .cloned()
        .collect();
    let work = agents::active_work(store, &me).await;
    Ok(json!({"caller": me, "agents": rows, "active_work": work, "my_group_members": mine, "my_subagents": mine,
              "count": rows.len(), "my_group_member_count": mine.len(), "my_subagent_count": mine.len()}))
}

fn not_found(given: &Value, name: &str) -> String {
    format!("Conversation not found: {}", repr(&json!(arg_str(given, name))))
}

/// The chat with its messages.
async fn chat_with_messages(api: &Api, id: &str) -> Result<Option<Value>, String> {
    let repo = api.repos.chats().await.map_err(err)?;
    let who = api.repos.who().await.map_err(err)?;
    repo.conv_get(who, id.to_string(), None, true).await.map_err(err)
}

async fn agent_transcript(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let Some(conv) = chat_with_messages(&api, &trimmed(args, "conv_id")).await? else { return Err(not_found(args, "conv_id")) };
    let messages = conv["messages"].as_array().cloned().unwrap_or_default();
    let coding_agent = Some(field(&conv, "coding_agent")).filter(|a| !a.is_empty()).unwrap_or_else(|| "ducky".into());
    Ok(json!({"conv_id": conv["id"], "title": conv["title"], "coding_agent": coding_agent, "transcript": agents::transcript(&messages)}))
}

async fn agent_stop(args: &Value, _who: &Value) -> Out {
    let api = app()?;
    let target = trimmed(args, "conv_id");
    // A running agent whose chat was deleted (or is mid-delete) can still be stopped by its id.
    if chat(&api, &target).await.is_none() && !RUNS.is_running(&target) {
        return Err(not_found(args, "conv_id"));
    }
    let cascade = arg_bool(args, "cascade");
    let mut targets = vec![target.clone()];
    if cascade {
        targets.extend(RUNS.children_of(&target));
    }
    // Nothing to stop in an idle chat: marking it stopped blocked its automatic wakes. A
    // stopped one's owed threads close and their senders get a receiver-cancelled notice.
    let mut stopped: Vec<String> = Vec::new();
    for cid in targets {
        if agents::stop_agent(&api, &cid, true).await {
            stopped.push(cid);
        }
    }
    Ok(json!({"stopped": stopped, "cascade": cascade}))
}

async fn append_chat_message(args: &Value, _who: &Value) -> Out {
    let text = truncate(arg_str(args, "content").trim(), MAX_MESSAGE_CHARS);
    if text.is_empty() {
        return Err("content must not be empty".into());
    }
    let api = app()?;
    let Some(conv) = chat_with_messages(&api, &trimmed(args, "conv_id")).await? else { return Err(not_found(args, "conv_id")) };
    let mut messages = conv["messages"].as_array().cloned().unwrap_or_default();
    let from = messages.len() as i64;
    messages.push(json!({"role": arg_str(args, "role"), "content": text, "ts": crate::store::now()}));
    let count = messages.len();
    let (id, title) = (conv["id"].clone(), conv["title"].clone());
    save_doc(&api, conv, Some((messages, from))).await?;
    Ok(json!({"id": id, "title": title, "message_count": count}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_message_is_cut_with_an_ellipsis() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "ab…");
    }

    #[test]
    fn a_failed_panel_answer_raises_its_error() {
        assert_eq!(ok("m", json!({"ok": false, "error": "Not a group chat"})), Err("Not a group chat".to_string()));
        assert_eq!(ok("group_stop", json!({"ok": false})), Err("group_stop failed".to_string()));
        assert!(ok("m", json!({"ok": true})).is_ok());
    }

    #[test]
    fn a_context_limit_reads_as_tokens() {
        assert_eq!(parse_tokens("200k"), 200_000);
        assert_eq!(parse_tokens(" 1.5M "), 1_500_000);
        assert_eq!(parse_tokens("200,000"), 200_000);
        assert_eq!(parse_tokens("lots"), 0);
        assert_eq!(parse_tokens(""), 0);
    }

    #[test]
    fn a_folder_is_inside_its_own_chain_only() {
        let folders = vec![json!({"id": "team", "parent_id": ""}), json!({"id": "sub", "parent_id": "team"}), json!({"id": "loop", "parent_id": "loop"})];
        assert!(folder_inside("sub", "team", &folders));
        assert!(folder_inside("team", "team", &folders));
        assert!(!folder_inside("loop", "team", &folders));
        assert!(!folder_inside("elsewhere", "team", &folders));
        assert_eq!(group_folder_of("", &[json!({"id": "f", "group_hub_id": ""})]), "");
    }

    #[test]
    fn the_sender_is_the_given_id_else_the_calling_chat() {
        assert_eq!(sender(" a ", &json!({"conv_id": "me"})), "a");
        assert_eq!(sender("", &json!({"conv_id": "me"})), "me");
        assert_eq!(sender("", &json!({})), "");
    }
}
