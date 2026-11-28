//! The team agent tools (`backend/tools/panel/ducky_panel.py`): group rosters, lanes and
//! agent mail, on the team's own panel methods and broker. Register:
//! `agent::teams::tools::tools()`. A tool missing here passes through to Python.
//!
//! Ported: `ducky_group_members`, `ducky_group_get_lanes`, `ducky_group_set_lane`,
//! `ducky_group_set_leader`, `ducky_group_stop`, `ducky_agent_send`, `ducky_agent_inbox`.
//!
//! Still Python's (each a Hand-off):
//! - `ducky_group_create`, `ducky_create_folder`: Hand-off: api/chats — `group_find_or_create`.
//! - `ducky_group_add_member`: Hand-off: api/chats — `group_add_member` (move_folder, as_leader).
//! - `ducky_group_invite`: Hand-off: agent/teams/tools.rs — profile lookup (`_resolve_ducky_profile`),
//!   `_lead_if_leaderless`, `_seat_leads` and the chat's context limit; `seats::invite` is ready.
//! - `ducky_spawn_chat`, `ducky_recycle_member`: Hand-off: agent/turn — starting a chat's turn
//!   and the handoff/twin of a member.
//! - `ducky_swarm_create`: Hand-off: api/chats — `group_find_or_create` (`swarm::validate` is ready).
//! - `ducky_finish_team`: Hand-off: agent/turn/questions.rs — the finish card, after group_create.
//! - `ducky_team_status`, `ducky_team_lock`: Hand-off: plugins — plugin data units.
//! - `ducky_agent_list`: Hand-off: agent/turn — `agent_state` and the journal's `active_work`.
//! - `ducky_agent_transcript`: Hand-off: agent/turn — `flatten_transcript`.
//! - `ducky_agent_stop`: Hand-off: agent/turn — `cancel_agent` and linked children.
//! - `ducky_send_chat_message`, `ducky_append_chat_message`, `ducky_task_handoff`:
//!   Hand-off: agent/turn — `run_message` and the task store.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{broker, groups, orchestrator, seats, send, Fields};
use crate::agent::plans::store::load_plan;
use crate::agent::plans::team::{chat, team_plan_for};
use crate::api::Api;
use crate::bridge::island_host;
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
    fn the_sender_is_the_given_id_else_the_calling_chat() {
        assert_eq!(sender(" a ", &json!({"conv_id": "me"})), "a");
        assert_eq!(sender("", &json!({"conv_id": "me"})), "me");
        assert_eq!(sender("", &json!({})), "");
    }
}
