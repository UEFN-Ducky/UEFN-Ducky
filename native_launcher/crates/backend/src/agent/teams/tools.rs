//! The team agent tools (`backend/tools/panel/ducky_panel.py`): group rosters, lanes and
//! agent mail, on the team's own panel methods and broker. Register:
//! `agent::teams::tools::tools()`. A tool missing here passes through to Python.
//!
//! Ported: `ducky_group_members`, `ducky_group_get_lanes`, `ducky_group_set_lane`,
//! `ducky_group_set_leader`, `ducky_group_stop`, `ducky_agent_send`, `ducky_agent_inbox`,
//! `ducky_group_create`, `ducky_create_folder`, `ducky_group_add_member`, `ducky_group_remove_member`, `ducky_group_invite`,
//! `ducky_team_status`, `ducky_team_lock`, `ducky_agent_list`, `ducky_agent_transcript`,
//! `ducky_agent_stop`, `ducky_append_chat_message`, `ducky_send_chat_message`, `ducky_spawn_chat`,
//! `ducky_recycle_member`, `ducky_finish_team`, `ducky_swarm_create` (a goal with its jobs, and
//! `from_plan`), `ducky_accounts` and `ducky_set_account` ([`seat_accounts`]), and
//! `ducky_edit_agent` ([`edit_agent`]).
//!
//! Not here: `ducky_task_handoff` is a tasks tool (the epic task store's
//! `build_handoff_prompt`), the tools seat's.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::swarm_create::swarm_create;
use super::{broker, edit_agent, groups, orchestrator, seat_accounts, seats, send, Fields};
use crate::agent::plans::store::load_plan;
use crate::agent::plans::team::{chat, team_plan_for};
use crate::agent::providers::models::Catalog;
use crate::agent::turn::agents;
use crate::agent::turn::run::Cancel;
use crate::agent::turn::state::{Runs, RUNS};
use crate::api::Api;
use crate::bridge::{island_host, stuck_watch};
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
when its current turn ends. If it must change course now, send it with ducky_agent_send(urgent=true): it reads \
that at its next step. To stop one, use ducky_agent_stop. Then end your turn and wait.";

const MAX_MESSAGE_CHARS: usize = 8000;
/// How long the person's send waits for the turn it replaces to end (a coding agent gets 15 s).
const REPLACE_WAIT: Duration = Duration::from_secs(20);

pub(super) type Out = Result<Value, String>;

pub(super) fn app() -> Result<Arc<Api>, String> {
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

/// [`tool!`] for one that seats or starts chats: a call stopped at its limit
/// (`limits::TEAM_STARTS`) leaves no half-built team, the work goes on to its end.
macro_rules! starts {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, who: Value| -> Called {
            let work = async move {
                let out = $run(&args, &who).await;
                answered($name, &args, out)
            };
            Box::pin(async move { stuck_watch::to_its_end(work).await.unwrap_or_else(|stopped| error($name, stopped.to_string())) })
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
        tool!("ducky_group_remove_member", group_remove_member),
        tool!("ducky_group_invite", group_invite),
        tool!("ducky_team_status", team_status),
        tool!("ducky_team_lock", team_lock),
        tool!("ducky_agent_list", agent_list),
        tool!("ducky_agent_transcript", agent_transcript),
        tool!("ducky_agent_stop", agent_stop),
        tool!("ducky_append_chat_message", append_chat_message),
        starts!("ducky_send_chat_message", send_chat_message),
        starts!("ducky_spawn_chat", spawn_chat),
        starts!("ducky_recycle_member", recycle_member),
        tool!("ducky_finish_team", finish_team),
        starts!("ducky_swarm_create", swarm_create_capped),
        tool!("ducky_accounts", list_accounts),
        tool!("ducky_set_account", set_account),
        tool!("ducky_edit_agent", change_agent),
    ])
}

/// The card's "Run at once" in a build's edits (the last one wins), at least 1.
fn run_at_once(args: &Value) -> Option<i64> {
    let edits = args["edits"].as_array()?;
    let said = edits.iter().rev().find_map(|e| {
        let raw = e.get("run_at_once")?;
        raw.as_i64().or_else(|| raw.as_str().and_then(|t| t.trim().parse().ok()))
    })?;
    Some(said.max(1))
}

/// `ducky_swarm_create` with its "Run at once" kept: the seat queue takes the cap before the
/// build seats anyone, so the team's first starts already wait under it. One cap for the app.
async fn swarm_create_capped(args: &Value, who: &Value) -> Out {
    if let Some(cap) = run_at_once(args) {
        crate::panel_chats::seat_queue::set_cap(Some(cap));
    }
    swarm_create(args, who).await
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
}

async fn list_accounts(args: &Value, who: &Value) -> Out {
    seat_accounts::accounts(args, who).await
}

async fn set_account(args: &Value, who: &Value) -> Out {
    seat_accounts::set_account(args, who).await
}

async fn change_agent(args: &Value, who: &Value) -> Out {
    edit_agent::edit_agent(args, who).await
}

pub(super) fn trimmed(args: &Value, name: &str) -> String {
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
pub(super) fn caller(who: &Value) -> String {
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
    if arg_bool(args, "urgent") {
        if truthy(&target_conv["is_group"]) {
            return Err("urgent goes to one member: pass that member's chat id, not the group's.".into());
        }
        return super::urgent::send(&api, &teams, &me, &target, &text, who, &root).await;
    }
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
    let api = app()?;
    let messages = broker::shared(&api).await?.read_inbox(&me).await;
    Ok(json!({"conv_id": me, "messages": messages}))
}

// --------------------------------------------------------------------------- groups

/// A stored text field, trimmed ("" for none).
pub(super) fn field(v: &Value, name: &str) -> String {
    v.get(name).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

fn err(e: impl ToString) -> String {
    e.to_string()
}

async fn folder_rows(api: &Arc<Api>) -> Result<Vec<Value>, String> {
    Ok(crate::api::chats::list_folders(Arc::clone(api), Fields::new()).await?.as_array().cloned().unwrap_or_default())
}

/// Save a chat's document (`save_conversation`); `appended` writes `messages[from..]` too.
pub(super) async fn save_doc(api: &Api, doc: Value, appended: Option<(Vec<Value>, i64)>) -> Result<(), String> {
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

/// Who may take `member` off a group: the person (`me` empty), the member itself (leaving),
/// or a leader of the group or of a group it is nested in.
fn may_remove(me: &str, member: &str, leaders: &[String]) -> bool {
    me.is_empty() || me == member || leaders.iter().any(|leader| leader == me)
}

/// `ducky_group_remove_member`: take a member off a group's roster and out of its folder.
/// No member = the calling chat leaves; no group = the caller's own group.
async fn group_remove_member(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let me = caller(who);
    let named = trimmed(args, "member_conv_id");
    let member = if named.is_empty() { me.clone() } else { named };
    if member.is_empty() {
        return Err("member_conv_id required".into());
    }
    let given = trimmed(args, "group_id");
    let hub = if given.is_empty() { own_group(&api, &member).await } else { resolve_group_hub_id(&api, &given, "").await? };
    if hub.is_empty() || hub == member {
        return Err("This chat is in no group. Pass group_id (a group hub id from ducky_group_members).".into());
    }
    let listed = seats::group_lane_authorities(Arc::clone(&api), fields([("group_id", json!(hub))])).await?;
    let leaders: Vec<String> = listed.as_array().into_iter().flatten().map(pystr).collect();
    if !may_remove(&me, &member, &leaders) {
        let ask = leaders.first().map_or_else(|| "ask the person".to_string(), |lead| format!("ask its leader (chat {lead})"));
        return Err(format!("Only the member itself, the group's leader or the person can take a member off a group: {ask}."));
    }
    let roster = ok("group_members", groups::group_members(Arc::clone(&api), fields([("group_id", json!(hub))])).await?)?;
    let on_it = roster["group_members"].as_array().into_iter().flatten().any(|row| pystr(&row["member_conv_id"]) == member);
    let filed = chat(&api, &member).await.is_some_and(|c| field(&c, "parent_conv_id") == hub);
    if !on_it && !filed {
        return Err(format!("Chat {member} is not a member of group {hub}."));
    }
    let was_leader = field(&roster, "leader_conv_id") == member;
    let sent = fields([("group_id", json!(hub)), ("member_conv_id", json!(member))]);
    let mut out = ok("group_remove", crate::api::chats::group_remove(Arc::clone(&api), sent).await?)?;
    out["removed"] = json!(member);
    out["group_id"] = json!(hub);
    out["folder_id"] = json!(chat(&api, &member).await.map(|c| field(&c, "folder_id")).unwrap_or_default());
    if was_leader {
        out["note"] = json!("It led the group: the first member left leads it now (leader_conv_id).");
    }
    Ok(out)
}

/// `_resolve_group_hub_id(group_id, folder_id)`: a hub, a member's group, or a group
/// folder's hub ("" for neither id); an id that names none of those is refused.
pub(super) async fn resolve_group_hub_id(api: &Arc<Api>, group_id: &str, folder_id: &str) -> Result<String, String> {
    let (gid, fid) = (group_id.trim(), folder_id.trim());
    if gid.is_empty() {
        return folder_hub(api, fid).await;
    }
    match chat(api, gid).await {
        Some(hub) if truthy(&hub["is_group"]) => return Ok(gid.to_string()),
        Some(hub) => {
            // A member's chat id (what a spawn answered with) means the group it sits in.
            let parent = field(&hub, "parent_conv_id");
            if !parent.is_empty() && chat(api, &parent).await.is_some_and(|p| truthy(&p["is_group"])) {
                return Ok(parent);
            }
        }
        // A group's folder id.
        None if fid.is_empty() => {
            if let Ok(found) = folder_hub(api, gid).await {
                return Ok(found);
            }
        }
        None => {}
    }
    Err(format!("{} is not a group hub. Pass the group hub id from ducky_group_create.", repr(&json!(gid))))
}

async fn folder_hub(api: &Arc<Api>, fid: &str) -> Result<String, String> {
    if fid.is_empty() || fid == "default" {
        return Ok(String::new());
    }
    let folders = folder_rows(api).await?;
    match folders.iter().find(|f| pystr(&f["id"]) == fid).map(|f| field(f, "group_hub_id")) {
        Some(hub) if !hub.is_empty() => Ok(hub),
        _ => Err(format!("Folder {} is not a group folder. Create one with ducky_group_create first.", repr(&json!(fid)))),
    }
}

/// `_hub_inside`: group `hub` is `outer` or nested in it (parent chain, then folders).
async fn hub_inside(api: &Arc<Api>, hub: &str, outer: &str) -> Result<bool, String> {
    let mut seen = std::collections::HashSet::new();
    let mut cur = hub.to_string();
    while !cur.is_empty() && seen.insert(cur.clone()) {
        if cur == outer {
            return Ok(true);
        }
        cur = chat(api, &cur).await.map(|c| field(&c, "parent_conv_id")).unwrap_or_default();
    }
    let folders = folder_rows(api).await?;
    let (inner, outer) = (group_folder_of(hub, &folders), group_folder_of(outer, &folders));
    Ok(!inner.is_empty() && !outer.is_empty() && folder_inside(&inner, &outer, &folders))
}

/// `_require_own_team`: an agent seats members only in its own group, one nested in it, or
/// a group it leads.
async fn require_own_team(api: &Arc<Api>, hub: &str, me: &str) -> Result<(), String> {
    if me.is_empty() || me == hub || chat(api, hub).await.is_some_and(|h| field(&h, "leader_conv_id") == me) {
        return Ok(());
    }
    let team = caller_team(api, me, &folder_rows(api).await?).await;
    if !team.is_empty() && !hub_inside(api, hub, &team).await? {
        return Err(format!("Spawn inside your own group: {team}"));
    }
    Ok(())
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
pub(super) fn parse_tokens(value: &str) -> i64 {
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
pub(crate) async fn resolve_ducky_profile(api: &Api, ducky: &str) -> Result<Option<Value>, String> {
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
    // An id it doesn't know: the panel answers for it.
    let gid = match resolve_group_hub_id(&api, &given, "").await {
        Ok(hub) if !hub.is_empty() => hub,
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
        ("thinking", json!(trimmed(args, "thinking"))),
        ("account", json!(trimmed(args, "account"))),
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
    // The chats without their messages, and one grouped count for `message_count`.
    let project = "_no_project".to_string();
    let counts = repo.conv_message_counts(account.id.clone(), project.clone()).await.map_err(err)?;
    let every = repo.conv_list(account, project, false).await.map_err(err)?;
    let store = api.repos.store().await.map_err(err)?;
    let cards = crate::terminals::manager::MANAGER.pending_cards();
    let mut states: HashMap<String, Value> = HashMap::new();
    for conv in every.iter().filter(|c| field(c, "folder_id") != "archive") {
        let id = pystr(&conv["id"]);
        if !RUNS.is_running(&id) {
            continue;
        }
        let approval = cards.iter().find(|card| card["conv_id"] == id.as_str() || card["lead_conv_id"] == id.as_str());
        let state = agents::agent_state(&api, &id, approval).await;
        states.insert(id, state);
    }
    let mut rows = agent_rows(&every, &counts, &me, &states, |id| RUNS.parent_of(id));
    let mut accounts = crate::agent::providers::accounts::Accounts::new(api.repos.data_dir()).snapshot().await.map_err(|e| e.0)?;
    seat_accounts::mark(&mut rows, &every, &mut accounts);
    let mine = my_members(&every, &rows, &me);
    let work = agents::active_work(store, &me).await;
    Ok(json!({"caller": me, "agents": rows, "active_work": work, "my_group_members": mine, "my_subagents": mine,
              "count": rows.len(), "my_group_member_count": mine.len(), "my_subagent_count": mine.len()}))
}

/// One row per chat outside the Archive. `states` holds the agent state of each running
/// chat (only running chats are in it); `parent_of` names a run's parent when the chat has none.
fn agent_rows(
    every: &[Value],
    counts: &HashMap<String, i64>,
    me: &str,
    states: &HashMap<String, Value>,
    parent_of: impl Fn(&str) -> Option<String>,
) -> Vec<Value> {
    let groups: HashSet<String> = every.iter().filter(|c| truthy(&c["is_group"])).map(|c| field(c, "id")).collect();
    let mut rows: Vec<Value> = Vec::new();
    for conv in every.iter().filter(|c| field(c, "folder_id") != "archive") {
        let id = pystr(&conv["id"]);
        let mut parent = field(conv, "parent_conv_id");
        if parent.is_empty() {
            parent = parent_of(&id).unwrap_or_default();
        }
        let state = states.get(&id);
        let active = state.is_some();
        let coding_agent = Some(field(conv, "coding_agent")).filter(|a| !a.is_empty()).unwrap_or_else(|| "ducky".into());
        let mut row = fields([("id", json!(id)), ("title", conv["title"].clone()), ("ducky", json!(field(conv, "ducky_name"))), ("coding_agent", json!(coding_agent)), ("active", json!(active))]);
        if let Some(Value::Object(state)) = state {
            row.extend(state.iter().filter(|(k, _)| matches!(k.as_str(), "state" | "since_s" | "detail")).map(|(k, v)| (k.clone(), v.clone())));
            let helpers = crate::panel_chats::helpers::working(&id);
            if helpers > 0 {
                row.insert("quick_helpers".into(), json!(helpers));
            }
        }
        let is_member = !parent.is_empty() && groups.contains(&parent);
        let count = counts.get(&id).copied().unwrap_or(0);
        row.extend(fields([
            ("parent_conv_id", json!(parent)),
            ("parent", json!(parent)),
            ("is_self", json!(id == me)),
            ("message_count", json!(count)),
            ("is_group_member", json!(is_member)),
        ]));
        if !truthy(&conv["is_group"]) {
            edit_agent::describe(conv, &mut row);
        }
        rows.push(Value::Object(row));
    }
    rows
}

/// The caller's group members: rows whose group is the caller or is led by the caller.
fn my_members(every: &[Value], rows: &[Value], me: &str) -> Vec<Value> {
    if me.is_empty() {
        return Vec::new();
    }
    let led: HashSet<String> =
        every.iter().filter(|c| field(c, "folder_id") != "archive" && field(c, "leader_conv_id") == me).map(|c| field(c, "id")).collect();
    rows.iter()
        .filter(|r| truthy(&r["is_group_member"]))
        .filter(|r| r["parent_conv_id"] == me || led.contains(&pystr(&r["parent_conv_id"])))
        .cloned()
        .collect()
}

fn not_found(given: &Value, name: &str) -> String {
    format!("Conversation not found: {}", repr(&json!(arg_str(given, name))))
}

/// The chat with its messages.
pub(crate) async fn chat_with_messages(api: &Api, id: &str) -> Result<Option<Value>, String> {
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

/// The workflow runner's `_post_to_chat`: `message` appended as it is. False: the chat is gone.
pub(crate) async fn append_message(api: &Api, conv_id: &str, message: Value) -> Result<bool, String> {
    let Some(conv) = chat_with_messages(api, conv_id.trim()).await? else { return Ok(false) };
    let mut messages = conv["messages"].as_array().cloned().unwrap_or_default();
    let from = messages.len() as i64;
    messages.push(message);
    save_doc(api, conv, Some((messages, from))).await?;
    Ok(true)
}

// --------------------------------------------------------------------------- running chats

pub const LEAD_NEEDS_PLAN: &str = "Not sent: your team works from your plan and you have none yet. Write it first with \
ducky_create_plan, one sub plan per member assigned to its chat id (seat members with \
ducky_group_invite): assigning a sub plan starts its member.";

/// `_project_root()`: the open island.
pub(super) async fn project_root(api: &Api) -> String {
    crate::api::settings::load(api).await.map(|st| pystr(st.get("uefn_project_root")).trim().to_string()).unwrap_or_default()
}

/// `_live_plan(load_plan(me))`.
async fn has_live_plan(api: &Api, me: &str, root: &str) -> bool {
    let plan = load_plan(api, me, root).await.ok().flatten();
    plan.is_some_and(|p| !matches!(p.get("status").map(pystr).filter(|s| !s.is_empty()).as_deref().unwrap_or("open"), "archived" | "finished" | "completed"))
}

/// `_lead_without_plan`: a lead with no live plan gives its members work only through one.
async fn lead_without_plan(api: &Api, teams: &orchestrator::Teams, me: &str, target: &str, root: &str) -> bool {
    teams.leads_receiver(me, target) && !has_live_plan(api, me, root).await
}

/// `_spawn_needs_plan`: seating work into a group the caller leads while its team has
/// members and it has no plan at all (a finished plan is no reason to refuse).
async fn spawn_needs_plan(api: &Api, me: &str, hub: &str, root: &str) -> bool {
    if me.is_empty() {
        return false;
    }
    let lead = chat(api, hub).await.map(|h| field(&h, "leader_conv_id")).unwrap_or_default();
    if lead != me && !orchestrator::load(api).await.leads_receiver(me, hub) {
        return false;
    }
    load_plan(api, me, root).await.ok().flatten().is_none() && super::keep::team_leaders(&crate::agent::plans::team::all_chats(api).await).contains(me)
}

/// `a2a_format.sender_label`. ponytail: a copy of `agents::sender_label`, which is private.
fn sender_label(conv_id: &str, title: &str, coding_agent: &str) -> String {
    let name = if title.trim().is_empty() { format!("chat {conv_id}") } else { format!("{title} (chat {conv_id})") };
    let agent = coding_agent.trim();
    if !agent.is_empty() && coding_agent != "ducky" { format!("{name} [{coding_agent}]") } else { name }
}

/// `_from_another_ducky`: a ducky's message into another chat says who sent it (else the
/// receiver reads it as the person's words), and shows in the group chat they share.
async fn from_another_ducky(api: &Api, receiver: &str, text: &str, sender: &str) -> String {
    if sender.is_empty() || sender == receiver || text.starts_with("[ducky:") {
        return text.to_string();
    }
    let Some(conv) = chat(api, sender).await else { return text.to_string() };
    let _ = seats::post(api, sender, receiver, text).await;
    let role = if orchestrator::load(api).await.leads_receiver(sender, receiver) {
        "[ducky:agent-message] This is an assignment from your group leader, who directs this team for the user. Do this work (within your role and the user's rules)."
    } else {
        "[ducky:agent-message] Sent into your chat by another ducky working for the user."
    };
    let own = |k: &str| conv.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let header = format!("[ducky:agent-message] from {}", sender_label(sender, &own("title"), &own("coding_agent")));
    format!("{header}\n{role}\n[ducky:agent-message] Answer here in this chat; it goes back to them.\n\n{text}")
}

/// `_acknowledge_chat_message`: the caller acted on what `receiver` reported.
async fn acknowledge(api: &Api, me: &str, receiver: &str) {
    if me.is_empty() {
        return;
    }
    if let Ok(mail) = broker::shared(api).await {
        // A lost acknowledgement leaves its report pending; the message was accepted.
        let _ = mail.acknowledge_reports(me, receiver).await;
    }
}

/// The chat's last assistant reply (`assistant_text` of a finished wait).
async fn last_reply(api: &Api, conv_id: &str) -> String {
    let conv = chat_with_messages(api, conv_id).await.ok().flatten().unwrap_or_default();
    let messages = conv["messages"].as_array().cloned().unwrap_or_default();
    messages.iter().rev().find(|m| m["role"] == "assistant").and_then(|m| m["content"].as_str()).unwrap_or_default().to_string()
}

/// `run_message_and_wait` on the chat's runner, with the reply text when it finished.
/// `pictures` go with the message as a person's would.
#[allow(clippy::too_many_arguments)] // Python's own keyword arguments
pub(crate) async fn run_and_wait(api: &Api, conv_id: &str, text: &str, mode: &str, parent: &str, timeout_sec: f64, cancel_on_timeout: bool, pictures: Vec<Value>) -> Value {
    run_turn_and_wait(api, conv_id, text, parent, timeout_sec, cancel_on_timeout, agents::chat_turn_with(conv_id, mode, pictures)).await
}

/// [`run_and_wait`] with the chat's `turn` in hand ([`agents::start_and_wait`]).
pub(crate) async fn run_turn_and_wait<F, Fut>(api: &Api, conv_id: &str, text: &str, parent: &str, timeout_sec: f64, cancel_on_timeout: bool, turn: F) -> Value
where
    F: FnOnce(String, Cancel) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let mut outcome = agents::start_and_wait(conv_id, text, parent, timeout_sec, cancel_on_timeout, turn).await;
    if outcome["status"] == "done" {
        outcome["assistant_text"] = json!(last_reply(api, conv_id).await);
    }
    outcome
}

/// `run_message(..., queue_if_busy=True)` on the chat's runner: "running" or "queued".
fn run(conv_id: &str, text: &str, mode: &str, parent: &str) -> &'static str {
    agents::start_message(conv_id, text, parent, agents::chat_turn(conv_id, mode))
}

/// The person's own send (no calling chat) replaces a busy chat's turn, as Python's
/// `queue_if_busy=bool(me)`; another agent's message waits for it, so no agent cuts a
/// member's work short. A turn that has not ended within `wait` gets the message right after.
async fn replace_for_person(runs: &Arc<Runs>, me: &str, conv_id: &str, wait: Duration) {
    if me.is_empty() && runs.cancel(conv_id, false) {
        let _ = runs.wait_for_idle(conv_id, wait).await;
    }
}

fn mode_of(args: &Value) -> String {
    Some(arg_str(args, "mode").to_lowercase()).filter(|m| !m.is_empty()).unwrap_or_else(|| "agent".into())
}

fn number(args: &Value, name: &str, default: f64) -> f64 {
    args.get(name).and_then(Value::as_f64).unwrap_or(default)
}

fn merged(mut base: Value, extra: Value) -> Value {
    if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    base
}

async fn send_chat_message(args: &Value, who: &Value) -> Out {
    let text = truncate(arg_str(args, "message").trim(), MAX_MESSAGE_CHARS);
    if text.is_empty() {
        return Err("message must not be empty".into());
    }
    let api = app()?;
    let conv_id = trimmed(args, "conv_id");
    let Some(target) = chat(&api, &conv_id).await else { return Err(format!("Conversation not found: {}", repr(&json!(conv_id)))) };
    if field(&target, "folder_id") == "archive" {
        return Err("Archived chats cannot run agents. Restore this chat or use an active ducky.".into());
    }
    let me = caller(who);
    let root = project_root(&api).await;
    if !me.is_empty() && me != conv_id {
        let teams = orchestrator::load(&api).await;
        let refusal = if works_alone(&api, &teams, &me, &conv_id, &root).await {
            Some(WORK_ALONE)
        } else if lead_uses_plan(&api, &teams, &me, &conv_id, &root).await {
            Some(LEAD_USES_PLAN)
        } else if lead_without_plan(&api, &teams, &me, &conv_id, &root).await {
            Some(LEAD_NEEDS_PLAN)
        } else {
            None
        };
        if let Some(reason) = refusal {
            return Ok(json!({"status": "not_sent", "sender": me, "reason": reason}));
        }
    }
    let text = from_another_ducky(&api, &conv_id, &text, &me).await;
    store_context_limit(&api, &conv_id, &arg_str(args, "context_limit")).await?;
    let mode = mode_of(args);
    if args.get("wait_for_reply").is_none_or(truthy) {
        replace_for_person(&RUNS, &me, &conv_id, REPLACE_WAIT).await;
        // The wait ends; the agent does not: a long task never dies for outlasting it.
        let wait = number(args, "timeout_sec", 180.0).clamp(5.0, 600.0);
        let outcome = run_and_wait(&api, &conv_id, &text, &mode, "", wait, false, Vec::new()).await;
        if outcome["status"] != "queued" {
            acknowledge(&api, &me, &conv_id).await;
        }
        return Ok(outcome);
    }
    // An agent never cancels the chat it messages: a busy one gets this when its turn ends.
    let status = run(&conv_id, &text, &mode, "");
    acknowledge(&api, &me, &conv_id).await;
    Ok(json!({"status": status, "conv_id": conv_id}))
}

/// `_seat_model`: a bare model name tied to the agent its caller named ("ducky" = the
/// model's own API).
/// ponytail: the provider of a bare model on "ducky" comes from its name's prefix; Python
/// also asks the plugin gateways and the model capability cache (`infer_provider`).
fn seat_model(model: &str, coding_agent: &str) -> String {
    let wanted = model.trim();
    let agent = coding_agent.trim().to_lowercase().replace('-', "_");
    if wanted.is_empty() || agent.is_empty() || wanted.contains(':') {
        return wanted.to_string();
    }
    if agent != "ducky" {
        return format!("{agent}:{wanted}");
    }
    let low = wanted.to_lowercase();
    let provider = [("claude", "anthropic"), ("gpt", "openai"), ("o1", "openai"), ("o3", "openai"), ("o4", "openai"), ("gemini", "gemini"), ("kimi", "kimi"), ("grok", "spacexai")]
        .iter()
        .find(|(prefix, _)| low.starts_with(prefix))
        .map(|(_, p)| *p);
    provider.map_or_else(|| wanted.to_string(), |p| format!("{p}:{wanted}"))
}

/// A seat asked for by its coding agent alone runs on that agent's own default model ("" for
/// "ducky" = the profile's). With no default known it is refused with the names: the first of
/// a list may be the dearest or an old one.
fn agents_default(catalog: &Catalog, coding_agent: &str) -> Result<String, String> {
    let agent = coding_agent.trim().to_lowercase().replace('-', "_");
    if agent.is_empty() || agent == "ducky" {
        return Ok(String::new());
    }
    let Some(offers) = catalog.agents.get(&agent) else {
        let known: Vec<&str> = catalog.agents.keys().map(String::as_str).collect();
        return Err(format!("No coding agent {} is ready. There are: {}.", repr(&json!(agent)), if known.is_empty() { "none".into() } else { known.join(", ") }));
    };
    let named = catalog.aliases.get(&agent).and_then(|names| names.get("default")).map(|model| model.trim()).filter(|model| !model.is_empty());
    match named.or_else(|| offers.models.contains("auto").then_some("auto")) {
        Some(model) => Ok(format!("{agent}:{model}")),
        None => Err(format!("{agent} has no default model: pass model too. It has: {}.", offers.models.iter().map(String::as_str).collect::<Vec<_>>().join(", "))),
    }
}

/// `group_find_or_create` for a spawn; its refusal raises.
async fn find_or_make_group(api: &Arc<Api>, name: &str, folder_id: &str) -> Result<String, String> {
    let sent = fields([("name", json!(name)), ("folder_id", json!(folder_id)), ("open_tab", json!(false))]);
    let made = crate::api::chats::group_find_or_create(Arc::clone(api), sent).await?;
    if !made.get("ok").is_some_and(truthy) {
        return Err(made.get("error").filter(|e| truthy(e)).map(pystr).unwrap_or_else(|| "group_create failed".into()));
    }
    Ok(field(&made, "id"))
}

/// The group a workflow's chats are seated in.
fn workflow_group_name(workflow: &str) -> String {
    let workflow = workflow.trim();
    if workflow.is_empty() { "Workflow runs".into() } else { format!("{workflow} runs") }
}

async fn spawn_chat(args: &Value, who: &Value) -> Out {
    let text = truncate(arg_str(args, "message").trim(), MAX_MESSAGE_CHARS);
    if text.is_empty() {
        return Err("message must not be empty".into());
    }
    let api = app()?;
    // With neither a model nor a coding agent the profile's own model seats it.
    let (model, agent) = (arg_str(args, "model"), trimmed(args, "coding_agent"));
    let model = if model.trim().is_empty() && !agent.is_empty() { agents_default(&seats::catalog().await, &agent)? } else { seat_model(&model, &agent) };
    let me = sender(&arg_str(args, "sender"), who);
    let ducky = arg_str(args, "ducky");
    if ducky.trim().is_empty() {
        let roster: Vec<Value> = crate::api::chats::for_teams::list_agent_profiles_available(&api)
            .await?
            .iter()
            .filter(|p| !field(p, "name").is_empty())
            .map(|p| json!({"name": p["name"], "when_to_use": p.get("when_to_use").filter(|w| truthy(w)).cloned().unwrap_or(json!(""))}))
            .collect();
        if roster.is_empty() {
            return Err("ducky is required".into());
        }
        let message = "No ducky selected. Pick the one whose when_to_use best fits this job, then call ducky_spawn_chat again with ducky=<name> and group_id=<hub>.";
        return Ok(json!({"status": "needs_ducky", "message": message, "duckies": roster}));
    }
    let root = project_root(&api).await;
    let caller_conv = if me.is_empty() { None } else { chat(&api, &me).await };
    let mut hub = resolve_group_hub_id(&api, &arg_str(args, "group_id"), &arg_str(args, "folder_id")).await?;
    let folder_name = trimmed(args, "folder_name");
    if hub.is_empty() && !folder_name.is_empty() {
        let parent = caller_conv.as_ref().map(|c| field(c, "folder_id")).unwrap_or_default();
        hub = find_or_make_group(&api, &folder_name, &parent).await?;
    }
    if hub.is_empty() {
        hub = own_group(&api, &me).await;
    }
    if let (true, Some(conv)) = (hub.is_empty(), &caller_conv) {
        // One group named after this chat. Leader is a pointer; the chat is not moved.
        let title = Some(field(conv, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| "Group".into());
        hub = find_or_make_group(&api, &title, &field(conv, "folder_id")).await?;
    }
    // A workflow step with no chat: its chats go in one "<workflow> runs" group, reused per run.
    let from_workflow = caller_conv.is_none() && crate::workflows::grants::in_workflow(who);
    if hub.is_empty() && from_workflow {
        hub = find_or_make_group(&api, &workflow_group_name(&crate::workflows::grants::workflow_name(who)), "").await?;
    }
    if hub.is_empty() {
        return Err("No group to seat this ducky in: pass group_id or folder_name.".into());
    }
    let name = trimmed(args, "name");
    let as_leader = arg_bool(args, "as_leader");
    let lead_seat = as_leader || name.to_lowercase().starts_with("lead:");
    // A workflow is no team lead and has no plan.
    if !from_workflow {
        require_own_team(&api, &hub, &me).await?;
        if !lead_seat {
            lead_if_leaderless(&api, &hub, &me).await?;
        }
        if spawn_needs_plan(&api, &me, &hub, &root).await {
            return Ok(json!({"status": "not_sent", "sender": me, "reason": LEAD_NEEDS_PLAN}));
        }
    }
    let Some(profile) = resolve_ducky_profile(&api, &ducky).await? else {
        return Err(format!("No ducky named {}. Call ducky_list_duckies to see available duckies.", repr(&json!(ducky))));
    };
    let lane = args.get("write_allowed").filter(|v| !v.is_null()).cloned();
    if lane.is_some() {
        lane_authority(&api, &hub, who).await?;
    }
    let mut ask = fields([
        ("group_id", json!(hub)),
        ("profile_id", json!(field(&profile, "id"))),
        ("write_allowed", lane.unwrap_or(Value::Null)),
        ("for_agent", json!(true)),
        ("exclude_conv_id", json!(me)),
        ("model", json!(model)),
        ("thinking", json!(trimmed(args, "thinking"))),
        ("account", json!(trimmed(args, "account"))),
    ]);
    if !name.is_empty() {
        ask.insert("name".into(), json!(name));
    }
    let seated = ok("group_invite", seats::group_seat_profile(Arc::clone(&api), ask).await?)?;
    let member = seated.get("member").cloned().unwrap_or_default();
    let conv_id = field(&member, "member_conv_id");
    if conv_id.is_empty() {
        return Err("group_invite did not return a member_conv_id".into());
    }
    if lead_seat {
        seat_leads(&api, &hub, &conv_id, as_leader).await?;
    }
    store_context_limit(&api, &conv_id, &arg_str(args, "context_limit")).await?;
    let text = from_another_ducky(&api, &conv_id, &text, &me).await;
    let mode = mode_of(args);
    let or = |v: String, fallback: &str| if v.is_empty() { fallback.to_string() } else { v };
    let mut base = json!({
        "conv_id": conv_id, "title": or(pystr_or(&member["name"]), &ducky), "folder_id": "",
        "ducky": or(or(pystr_or(&member["ducky_name"]), &pystr_or(&member["name"])), &ducky), "group_id": hub,
        "coding_agent": or(pystr_or(&member["coding_agent"]), "ducky"), "model": pystr_or(&member["model"]), "provider": "",
        "write_allowed": member.get("write_allowed").cloned().unwrap_or(Value::Null),
    });
    for name in ["thinking", "account"].into_iter().filter(|name| truthy(&seated[*name])) {
        base[name] = seated[name].clone();
    }
    if let Some(fresh) = chat(&api, &conv_id).await {
        base["folder_id"] = json!(pystr_or(&fresh["folder_id"]));
        base["model"] = json!(or(pystr_or(&fresh["model"]), &pystr(&base["model"])));
        base["provider"] = json!(pystr_or(&fresh["provider"]));
        base["coding_agent"] = json!(or(pystr_or(&fresh["coding_agent"]), &pystr(&base["coding_agent"])));
    }
    let parent = if me.is_empty() { hub.clone() } else { me.clone() };
    let mail = broker::shared(&api).await?;
    let timeout_sec = number(args, "timeout_sec", 180.0);
    if args.get("wait_for_reply").is_none_or(truthy) {
        // External coding agents run until they finish or the person stops them.
        let external = base["coding_agent"] != "ducky";
        let wait = if external { 0.0 } else { timeout_sec.clamp(5.0, 900.0) };
        let mut outcome = run_and_wait(&api, &conv_id, &text, &mode, &parent, wait, !external && me.is_empty(), Vec::new()).await;
        let status = pystr(&outcome["status"]);
        if (status == "timeout" || status == "queued") && !me.is_empty() {
            // ponytail: Python also posts the result at once (`on_agent_stopped`) when the
            // member finished between the wait and here; this thread delivers it at its next end.
            let rid = mail.open_thread(&me, &conv_id, "", true, crate::store::now()).await?;
            let lead_in = if status == "queued" {
                "The member is busy with an earlier task; this one runs right after it.".to_string()
            } else {
                format!("No reply within {timeout_sec:.0}s — the member is STILL WORKING.")
            };
            outcome["response_id"] = json!(rid);
            outcome["error"] = json!(format!("{lead_in} Its result will arrive as a [ducky:agent-message] (response_id {rid}). Do NOT re-spawn; finish your turn."));
        }
        return Ok(merged(base, outcome));
    }
    let response_id = if me.is_empty() { String::new() } else { mail.open_thread(&me, &conv_id, "", true, crate::store::now()).await? };
    // Queue behind a busy member's turn, never cancel it.
    let status = run(&conv_id, &text, &mode, &parent);
    Ok(merged(base, json!({"status": status, "response_id": response_id})))
}

/// `reset_context(conv, ["session"])`: a fresh agent session in the same chat, every
/// message kept. Between tasks only: a working agent is never stopped for it.
/// ponytail: Python also drops the chat's prompt cache, which lives in its runner.
async fn reset_session(api: &Api, conv_id: &str) -> Result<(), String> {
    let Some(mut conv) = chat(api, conv_id).await else { return Err(format!("Conversation not found: {}", repr(&json!(conv_id)))) };
    if RUNS.is_running(conv_id) {
        return Err("This chat's agent is working; start a fresh session after its turn ends.".into());
    }
    conv["upstream_session_id"] = json!("");
    conv["coding_agent_stats"] = Value::Null;
    save_doc(api, conv, None).await
}

async fn recycle_member(args: &Value, who: &Value) -> Out {
    let old_id = trimmed(args, "conv_id");
    if old_id.is_empty() {
        return Err("conv_id must not be empty".into());
    }
    let api = app()?;
    let Some(old) = chat(&api, &old_id).await else { return Err(format!("Conversation not found: {}", repr(&json!(old_id)))) };
    if truthy(&old["is_group"]) {
        return Err("Cannot recycle a group hub — target a group member chat.".into());
    }
    let parent = field(&old, "parent_conv_id");
    if parent.is_empty() || !chat(&api, &parent).await.is_some_and(|p| truthy(&p["is_group"])) {
        return Err("Recycle targets group members only (parent must be a group hub). Seat agents with ducky_group_invite / ducky_spawn_chat(group_id=…).".into());
    }
    // ponytail: the turns run on the chat's runner as itself; Python also keeps the chat's
    // `started_by` (who approved its terminal) on both turns.
    let mode = mode_of(args);
    let timeout_sec = number(args, "timeout_sec", 180.0);
    let budget = agents::Budget::default();
    let handoff_wait = budget.handoff(timeout_sec);
    let handoff = run_and_wait(&api, &old_id, agents::HANDOFF_PROMPT, &mode, &parent, handoff_wait, false, Vec::new()).await;
    let handoff_text = agents::handoff_text(&handoff, handoff_wait);
    // The hand-off's reply lands before its run is idle, and the reset refuses a running chat.
    RUNS.wait_for_idle(&old_id, std::time::Duration::from_secs_f64(budget.left(0.0))).await;
    reset_session(&api, &old_id).await?;
    let member = chat(&api, &old_id).await.unwrap_or_else(|| old.clone());
    let spawn_text = agents::recycle_message(&handoff_text, &arg_str(args, "continue_message"));
    let base = json!({
        "status": "recycled", "old_conv_id": old_id, "old_title": old["title"], "conv_id": member["id"], "title": member["title"],
        "folder_id": member["folder_id"], "ducky": pystr_or(&member["ducky_name"]), "parent_conv_id": parent, "group_id": parent,
        "handoff_status": handoff["status"], "handoff_chars": handoff_text.chars().count(),
        "coding_agent": Some(pystr_or(&member["coding_agent"])).filter(|a| !a.is_empty()).unwrap_or_else(|| "ducky".into()),
        "model": pystr_or(&member["model"]),
    });
    if args.get("wait_for_reply").is_none_or(truthy) {
        // Whatever the hand-off left of the call's budget; the member keeps working after.
        let outcome = run_and_wait(&api, &old_id, &spawn_text, &mode, &parent, budget.reply(timeout_sec), false, Vec::new()).await;
        return Ok(merged(base, outcome));
    }
    let me = sender(&arg_str(args, "sender"), who);
    let response_id = if me.is_empty() { String::new() } else { broker::shared(&api).await?.open_thread(&me, &old_id, "", true, crate::store::now()).await? };
    let status = match run(&old_id, &spawn_text, &mode, &parent) {
        "queued" => "queued",
        _ => "running",
    };
    Ok(merged(base, json!({"status": status, "response_id": response_id})))
}

/// `_members`: the seats owning a sub plan (a group owner counts all its chats), never the lead.
async fn team_members(api: &Api, plan: &Value) -> Vec<String> {
    let lead = field(plan, "chat_id");
    let mut owners = Vec::new();
    let mut queue: Vec<Value> = plan["nodes"].as_array().cloned().unwrap_or_default();
    let mut at = 0;
    while at < queue.len() {
        let node = queue[at].clone();
        at += 1;
        let owner = field(&node, "assignee");
        if !owner.is_empty() {
            owners.push(owner);
        }
        queue.extend(node["children"].as_array().cloned().unwrap_or_default());
    }
    let mut seen = std::collections::HashSet::new();
    owners.retain(|o| seen.insert(o.clone()));
    let mut seats = Vec::new();
    let mut every: Option<Vec<Value>> = None;
    for owner in owners {
        let Some(conv) = chat(api, &owner).await else { continue };
        if !truthy(&conv["is_group"]) {
            seats.push(owner);
            continue;
        }
        if every.is_none() {
            every = Some(crate::agent::plans::team::all_chats(api).await);
        }
        let inside = every.iter().flatten().filter(|c| field(c, "parent_conv_id") == owner && !truthy(&c["is_group"]));
        seats.extend(inside.map(|c| field(c, "id")));
    }
    let mut seen = std::collections::HashSet::new();
    seats.retain(|s| !s.is_empty() && *s != lead && seen.insert(s.clone()));
    seats
}

/// `lanes.resolve_lane`: the seat's lane from its hub's roster; empty when it has none.
/// ponytail: a lane with no `lane_root` stays as stored; Python (and the writer's
/// `lane_for`) anchor it to the hub chat's project.
async fn seat_lane(api: &Api, env: &crate::files::lanes::Env, conv: &Value) -> Vec<String> {
    let Some(hub) = chat(api, &field(conv, "parent_conv_id")).await.filter(|h| truthy(&h["is_group"])) else { return Vec::new() };
    let id = field(conv, "id");
    let Some(row) = hub["group_members"].as_array().into_iter().flatten().find(|m| field(m, "member_conv_id") == id) else { return Vec::new() };
    let lane = crate::files::lanes::stored_lane(row.get("write_allowed"));
    crate::files::lanes::anchor_lane(env, lane.as_deref(), &field(row, "lane_root")).unwrap_or_default()
}

/// `finish_card`: the `ui: finish_team` payload, each seat's commits since the plan began
/// and what is still uncommitted in its lanes.
async fn finish_card(api: &Api, plan: &Value) -> Out {
    use crate::files::lane_git::{lane_commits, lane_dirty_files};
    let mut env = super::env(api).await?;
    // `tick_gate._bases`: relative lane globs mean the open project itself, not an island's
    // first workspace folder (its Content).
    let open = project_root(api).await.replace('\\', "/").trim_end_matches('/').to_string();
    if let Some(at) = env.roots.iter().position(|r| !open.is_empty() && r.eq_ignore_ascii_case(&open)) {
        let root = env.roots.remove(at);
        env.roots.insert(0, root);
    }
    let since = plan["created_at"].as_f64().unwrap_or(0.0);
    let mut seats = Vec::new();
    let (mut commits, mut dirty) = (0, 0);
    for cid in team_members(api, plan).await {
        let conv = chat(api, &cid).await;
        let name = conv.as_ref().and_then(|c| [field(c, "ducky_name"), field(c, "title")].into_iter().find(|n| !n.is_empty())).unwrap_or_else(|| cid.clone());
        let lane = match &conv {
            Some(c) => seat_lane(api, &env, c).await,
            None => Vec::new(),
        };
        let (made, open) = if lane.is_empty() { (Vec::new(), Vec::new()) } else { (lane_commits(&env, &lane, since).await, lane_dirty_files(&env, &lane).await) };
        commits += made.len();
        dirty += open.len();
        seats.push(json!({"conv_id": cid, "name": name, "lanes": lane, "commits": made, "dirty": open}));
    }
    let n = seats.len();
    Ok(json!({
        "ok": true, "ui": "finish_team", "status": "needs_confirm", "plan_id": field(plan, "id"), "plan_title": pystr_or(&plan["title"]),
        "lead": field(plan, "chat_id"), "seats": seats, "totals": {"seats": n, "commits": commits, "uncommitted": dirty},
        "text": format!("Finish team: {n} seats · {commits} commits · {dirty} uncommitted · Archive team"),
    }))
}

/// `ducky_archive_chats(conv_ids=…)` as it answers: its one Yes/No card in the calling
/// chat (a Stop or a card that can't be shown is a No), then the archive.
async fn archive_chats(conv_ids: &[String], who: &Value) -> Value {
    let Some(called) = crate::tools::run("ducky_archive_chats", &json!({"conv_ids": conv_ids}), who) else { return json!({"ok": false}) };
    let res = called.await;
    let text = pystr(&res["content"][0]["text"]);
    if truthy(&res["isError"]) {
        return json!({"ok": false, "error": text});
    }
    serde_json::from_str(&text).unwrap_or_else(|_| json!({"ok": false}))
}

/// `archive_team`: every member archived (the person says yes once), the lead kept, the
/// members' terminals closed. A No keeps the card as it was, with the error.
async fn archive_team(api: &Api, plan: &Value, who: &Value) -> Out {
    let members = team_members(api, plan).await;
    if members.is_empty() {
        return Ok(json!({"ok": true, "ui": "finish_team", "status": "done", "archived": [], "terminals_closed": []}));
    }
    let out = archive_chats(&members, who).await;
    if !out.get("ok").is_some_and(truthy) {
        let mut card = finish_card(api, plan).await?;
        card["ok"] = json!(false);
        card["error"] = out.get("error").filter(|e| truthy(e)).cloned().unwrap_or_else(|| json!("Nothing was archived."));
        return Ok(card);
    }
    let closed = crate::terminals::manager::MANAGER.close_chat_terminals(api, &members, crate::terminals::session::now(), false).await;
    let archived = out.get("archived").filter(|a| truthy(a)).cloned().unwrap_or_else(|| json!(members));
    Ok(json!({"ok": true, "ui": "finish_team", "status": "done", "lead": field(plan, "chat_id"), "archived": archived, "terminals_closed": closed}))
}

/// ponytail: `retire_swapped_seat` (a swap's old chat archived at once) is the swap's own
/// step and not a tool; it stays with its caller.
async fn finish_team(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let lead = Some(trimmed(args, "chat_id")).filter(|c| !c.is_empty()).unwrap_or_else(|| caller(who));
    let root = project_root(&api).await;
    let plan = if lead.is_empty() { None } else { load_plan(&api, &lead, &root).await?.map(Value::Object) };
    let Some(plan) = plan else { return Ok(json!({"ok": false, "error": format!("No plan for chat {}.", repr(&json!(lead)))})) };
    if arg_bool(args, "confirm") {
        archive_team(&api, &plan, who).await
    } else {
        finish_card(&api, &plan).await
    }
}

/// `str(value or "")`.
fn pystr_or(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_persons_own_send_replaces_a_busy_turn_and_an_agents_waits_for_it() {
        let runs = Arc::new(Runs::default());
        runs.start("busy", "r1", |cancel| async move { cancel.wait().await }).unwrap();
        replace_for_person(&runs, "lead-chat", "busy", Duration::from_millis(50)).await;
        assert!(runs.is_running("busy"), "another agent's message never stops the turn");
        replace_for_person(&runs, "", "busy", Duration::from_secs(5)).await;
        assert!(!runs.is_running("busy"), "the person's send ended the running turn first");
        replace_for_person(&runs, "", "idle", Duration::from_millis(50)).await;
        assert!(!runs.is_running("idle"));
    }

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
    fn a_bare_model_is_tied_to_the_named_agent() {
        assert_eq!(seat_model("gpt-5", ""), "gpt-5");
        assert_eq!(seat_model("gpt-5", "Codex"), "codex:gpt-5");
        assert_eq!(seat_model("x", "gemini-cli"), "gemini_cli:x");
        assert_eq!(seat_model("claude-opus-5", "ducky"), "anthropic:claude-opus-5");
        assert_eq!(seat_model("cursor:a", "ducky"), "cursor:a");
        assert_eq!(seat_model("local-thing", "ducky"), "local-thing");
    }

    #[test]
    fn a_coding_agent_alone_takes_its_own_default_never_the_first_of_its_list() {
        let catalog: Catalog = serde_json::from_value(json!({
            "coding_agents": ["claude_code", "codex", "cursor"],
            "agents": {"claude_code": {"models": ["opus", "sonnet"]}, "codex": {"models": ["gpt-5.4", "gpt-4"]}, "cursor": {"models": ["auto", "a"]}},
            "aliases": {"claude_code": {"default": "sonnet"}},
        }))
        .unwrap();
        assert_eq!(agents_default(&catalog, "Claude-Code").unwrap(), "claude_code:sonnet");
        assert_eq!(agents_default(&catalog, "cursor").unwrap(), "cursor:auto");
        assert_eq!(agents_default(&catalog, "codex").unwrap_err(), "codex has no default model: pass model too. It has: gpt-4, gpt-5.4.");
        assert_eq!(agents_default(&catalog, "gemini").unwrap_err(), "No coding agent 'gemini' is ready. There are: claude_code, codex, cursor.");
        assert_eq!(agents_default(&catalog, "ducky").unwrap(), "");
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

    #[test]
    fn a_member_leaves_itself_and_only_a_leader_or_the_person_removes_others() {
        let leaders = ["lead".to_string(), "outer".to_string()];
        assert!(may_remove("m", "m", &leaders), "leaving");
        assert!(may_remove("", "m", &leaders), "the person");
        assert!(may_remove("outer", "m", &leaders), "an outer group's leader");
        assert!(!may_remove("stranger", "m", &leaders));
    }

    #[test]
    fn the_agent_list_counts_messages_without_loading_them() {
        // Listed without messages, as conv_list(.., false) gives them.
        let every = vec![
            json!({"id": "team", "title": "Team", "is_group": true, "leader_conv_id": "lead", "folder_id": "", "messages": []}),
            json!({"id": "m1", "title": "Member", "ducky_name": "Dev", "coding_agent": "claude_code", "parent_conv_id": "team", "folder_id": "", "messages": []}),
            json!({"id": "lead", "title": "Lead", "folder_id": "", "messages": []}),
            json!({"id": "old", "title": "Old", "parent_conv_id": "team", "folder_id": "archive", "messages": []}),
        ];
        let counts = HashMap::from([("team".to_string(), 4), ("m1".to_string(), 7), ("old".to_string(), 2)]);
        let states = HashMap::from([("m1".to_string(), json!({"state": "working", "since_s": 3, "detail": "x", "other": 1}))]);
        let rows = agent_rows(&every, &counts, "lead", &states, |_| None);
        assert_eq!(
            rows,
            vec![
                json!({"id": "team", "title": "Team", "ducky": "", "coding_agent": "ducky", "active": false, "parent_conv_id": "", "parent": "",
                       "is_self": false, "message_count": 4, "is_group_member": false}),
                json!({"id": "m1", "title": "Member", "ducky": "Dev", "coding_agent": "claude_code", "active": true, "state": "working", "since_s": 3,
                       "detail": "x", "parent_conv_id": "team", "parent": "team", "is_self": false, "message_count": 7, "is_group_member": true}),
                json!({"id": "lead", "title": "Lead", "ducky": "", "coding_agent": "ducky", "active": false, "parent_conv_id": "", "parent": "",
                       "is_self": true, "message_count": 0, "is_group_member": false}),
            ],
            "the archived chat is left out and the empty one counts 0"
        );
        assert_eq!(my_members(&every, &rows, "lead"), vec![rows[1].clone()], "the leader's group member");
        assert_eq!(my_members(&every, &rows, "team"), vec![rows[1].clone()], "the group's own member");
        assert!(my_members(&every, &rows, "").is_empty());
        assert!(my_members(&every, &rows, "m1").is_empty());
        // A run's parent stands in for a chat that names none.
        let rows = agent_rows(&every, &counts, "", &HashMap::new(), |id| (id == "lead").then(|| "team".to_string()));
        assert_eq!(rows[2]["parent_conv_id"], "team");
        assert_eq!(rows[2]["is_group_member"], true);
    }

    #[test]
    fn a_workflows_chats_share_one_group_per_workflow() {
        assert_eq!(workflow_group_name(" Run until it passes "), "Run until it passes runs");
        assert_eq!(workflow_group_name(""), "Workflow runs");
    }

    /// Seats held by this test, each running once it started.
    #[derive(Default)]
    struct Held(std::collections::BTreeSet<String>);

    impl crate::panel_chats::seat_queue::Slots for Held {
        fn held(&self) -> Vec<String> {
            self.0.iter().cloned().collect()
        }
        fn release(&mut self, conv: &str) {
            self.0.remove(conv);
        }
        fn agent_running(&self, conv: &str) -> bool {
            self.0.contains(conv)
        }
    }

    #[test]
    fn a_team_built_with_run_at_once_two_starts_two_seats_and_the_third_waits() {
        let args = json!({"goal": "G", "confirm": true, "edits": [{"seat": "A", "model": "m"}, {"run_at_once": 4}, {"run_at_once": "2"}]});
        let cap = run_at_once(&args);
        assert_eq!(cap, Some(2), "the last Run at once edit wins");
        assert_eq!(run_at_once(&json!({"edits": [{"run_at_once": 0}]})), Some(1));
        assert_eq!(run_at_once(&json!({"goal": "G"})), None, "no edit: the cap stays as it is");
        // The cap the build hands the seat queue: two seats start, the third waits in line.
        let (mut line, mut held) = (crate::panel_chats::seat_queue::Line::default(), Held::default());
        assert_eq!(line.set_run_at_once(cap, &mut held, 0.0).0, 2);
        let mut got = Vec::new();
        for seat in ["s0", "s1", "s2"] {
            let (said, drain) = line.request(seat, &mut held, 0.0);
            for started in drain.start {
                held.0.insert(started.clone());
                line.started(&started, true, &mut held, 0.0);
            }
            got.push(said);
        }
        assert_eq!(got, ["started", "started", "queued"]);
        assert_eq!(line.waiting_seats(), ["s2"]);
    }
}
