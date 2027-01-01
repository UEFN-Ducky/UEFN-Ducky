//! Teams: mail between agents ([`broker`]), who leads whom ([`orchestrator`]) and each
//! member's write lane (the rules are `files::lanes`; the lanes live on the group's roster).
//! Queued mail wakes its receiver and a turn's end answers its senders ([`deliver`]).

pub mod broker;
pub mod deliver;
pub mod edit_agent;
pub mod group_turn;
pub mod groups;
pub mod hubs;
pub mod keep;
pub mod lead_wake;
pub mod login_hold;
pub mod runaway;
pub mod orchestrator;
mod schedule;
pub mod seat_accounts;
pub mod seats;
pub mod small_plan;
pub mod swarm;
pub mod swarm_create;
pub mod swarm_preview;
pub mod swarm_routing;
pub mod tools;
pub mod urgent;

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use serde_json::{json, Map, Value};

use crate::api::chats::{group_add_member, group_create, group_find_or_create};
use crate::api::{Api, Method, Reach};
use crate::files::lanes::{self, Env};
use crate::store::pyjson::{pystr, truthy};
use broker::Send;
use groups::{group_members, group_stop};
use seats::{group_invite, group_lane_authorities, group_seat_profile, group_set_member_lane, group_set_member_model, post_team_message};
use swarm_create::{plan_launch, plan_set_planned_assignee};

type Fields = Map<String, Value>;

/// Every team method, by its name in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! {
        agent_send, agent_broker_call, group_check_lane, group_get_lanes, group_members, group_stop,
        group_invite, group_seat_profile, group_set_member_lane, group_set_member_model, group_lane_authorities, post_team_message,
        plan_launch, plan_set_planned_assignee, group_create, group_find_or_create, group_add_member,
    }
}

/// The parity probes, only under the tests: the keeper (`/__rs/agent/teams/keep`), the
/// team tools (`/__rs/agent/teams/tool`, `{name, args, identity}` → the `CallToolResult`),
/// `suggest_swarm` (`/__rs/agent/teams/suggest`, `{plan}` → the suggestion or null) and the
/// member card ([`hubs::probe`], `/__rs/agent/teams/hub`) and a group's round with fake
/// members ([`group_turn::probe`], `/__rs/agent/teams/group_turn`); the team methods are
/// checked through `/__panel_api`.
pub fn routes(api: Arc<Api>) -> Router {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return Router::new();
    }
    let round_api = Arc::clone(&api);
    let round = move |axum::Json(body): axum::Json<Value>| {
        let api = Arc::clone(&round_api);
        async move { axum::Json(group_turn::probe(&api, &body).await) }
    };
    let probe = move |axum::Json(body): axum::Json<Value>| {
        let api = Arc::clone(&api);
        async move { axum::Json(keep::probe(&api, &body).await) }
    };
    let tool = |axum::Json(body): axum::Json<Value>| async move {
        let name = pystr(&body["name"]);
        let args = if body["args"].is_object() { body["args"].clone() } else { json!({}) };
        let table = tools::tools();
        axum::Json(match table.get(name.as_str()) {
            Some(run) => run(args, body.get("identity").cloned().unwrap_or(json!({}))).await,
            None => json!({"error": format!("{name} is not a Rust team tool")}),
        })
    };
    let suggest = |axum::Json(body): axum::Json<Value>| async move { axum::Json(swarm_create::suggest_swarm(&body["plan"]).unwrap_or(Value::Null)) };
    let hub = |axum::Json(body): axum::Json<Value>| async move { axum::Json(hubs::probe(&body)) };
    Router::new()
        .route("/__rs/agent/teams/keep", axum::routing::post(probe))
        .route("/__rs/agent/teams/tool", axum::routing::post(tool))
        .route("/__rs/agent/teams/suggest", axum::routing::post(suggest))
        .route("/__rs/agent/teams/hub", axum::routing::post(hub))
        .route("/__rs/agent/teams/group_turn", axum::routing::post(round))
}

fn text(v: Option<&Value>) -> String {
    v.filter(|v| !v.is_null()).map(pystr).unwrap_or_default()
}

fn refused(err: String) -> Value {
    json!({"ok": false, "error": err})
}

// --------------------------------------------------------------------------- mail

async fn send(api: &Api, sender: &str, receiver: &str, body: &str, expect_reply: bool, response_id: &str) -> Result<Value, String> {
    let teams = orchestrator::load(api).await;
    let msg = Send { sender, receiver, body, expect_reply, response_id, id: "", urgent: false };
    let answer = broker::shared(api).await?.send(&teams, msg, crate::store::now()).await?;
    // `_show_in_group_chat`: the team talks where the person reads; a failed note never
    // fails the send.
    let _ = seats::post(api, sender, receiver, body).await;
    Ok(answer)
}

/// `agent_send`: the broker's answer, or why it was refused.
async fn agent_send(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (sender, to, message, rid) = (text(args.get("sender")), text(args.get("to")), text(args.get("message")), text(args.get("response_id")));
    let expect = args.get("expect_reply").is_some_and(truthy);
    Ok(match send(&api, &sender, &to, &message, expect, &rid).await {
        Ok(value) => json!({"ok": true, "value": value}),
        Err(err) => refused(err),
    })
}

/// One argument of a Python call: positional `index`, or by `name`.
fn param<'a>(args: &'a [Value], kwargs: &'a Fields, index: Option<usize>, name: &str) -> Option<&'a Value> {
    kwargs.get(name).or_else(|| index.and_then(|i| args.get(i)))
}

/// `agent_broker_call`: the tool server's broker calls.
async fn agent_broker_call(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let operation = text(args.get("operation"));
    let positional = args.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
    let kwargs = args.get("kwargs").and_then(Value::as_object).cloned().unwrap_or_default();
    let arg = |i: Option<usize>, name: &str| text(param(&positional, &kwargs, i, name));
    let flag = |i: Option<usize>, name: &str| param(&positional, &kwargs, i, name).is_some_and(truthy);
    let known = ["send", "read_inbox", "send_notice", "open_thread", "close_thread", "open_threads_for_receiver", "stats", "on_agent_stopped", "on_agent_cancelled_by_user", "acknowledge_reports", "acknowledge_plan_changes"];
    if !known.contains(&operation.as_str()) {
        return Ok(refused("Unknown broker operation".into()));
    }
    let broker = broker::shared(&api).await?;
    let now = crate::store::now();
    let value = match operation.as_str() {
        "send" => send(&api, &arg(None, "sender_conv_id"), &arg(None, "receiver_conv_id"), &arg(None, "body"), flag(None, "expect_reply"), &arg(None, "response_id")).await,
        "read_inbox" => Ok(Value::Array(broker.read_inbox(&arg(Some(0), "conv_id")).await)),
        "send_notice" => broker.notice(&arg(None, "sender_conv_id"), &arg(None, "receiver_conv_id"), &arg(None, "body"), now).await.map(|_| Value::Null),
        "open_thread" => broker.open_thread(&arg(Some(0), "sender_conv_id"), &arg(Some(1), "receiver_conv_id"), &arg(Some(2), "response_id"), flag(None, "deliver_result"), now).await.map(Value::from),
        "close_thread" => broker.close_thread(&arg(Some(0), "response_id"), flag(None, "unanswered"), now).await.map(|t| t.map_or(Value::Null, |t| t.to_json())),
        "open_threads_for_receiver" => Ok(broker.open_threads_for(&arg(Some(0), "receiver_conv_id")).await.iter().map(broker::Thread::to_json).collect()),
        "acknowledge_reports" => broker.acknowledge_reports(&arg(Some(0), "coordinator_id"), &arg(Some(1), "member_id")).await.map(|()| Value::Null),
        "acknowledge_plan_changes" => {
            let plan = |i, name| param(&positional, &kwargs, Some(i), name).cloned().unwrap_or(Value::Null);
            crate::agent::plans::after::acknowledge_plan_changes(&api, &plan(0, "previous"), &plan(1, "plan"), &arg(Some(2), "actor_id")).await.map(|()| Value::Null)
        }
        "stats" => deliver::stats(&api).await,
        "on_agent_stopped" => {
            deliver::on_agent_stopped(&api, &arg(Some(0), "conv_id"), &arg(Some(1), "reason")).await;
            Ok(Value::Null)
        }
        "on_agent_cancelled_by_user" => crate::agent::turn::agents::on_agent_cancelled_by_user(&api, &arg(Some(0), "conv_id")).await.map(|()| Value::Null),
        other => Err(format!("{other} is not a broker operation")),
    };
    Ok(match value {
        Ok(value) => json!({"ok": true, "value": value}),
        Err(err) => refused(err),
    })
}

// --------------------------------------------------------------------------- lanes

pub(super) async fn env(api: &Api) -> Result<Env, String> {
    let roots = crate::api::project_files::lane_roots(api).await?;
    Ok(Env::new(roots, &crate::files::paths::sandboxes_root().to_string_lossy()))
}

/// The group chat, or None when the id is not a group's.
async fn group(api: &Api, group_id: &str) -> Option<Value> {
    crate::agent::plans::team::chat(api, group_id).await.filter(|chat| chat.get("is_group").is_some_and(truthy))
}

/// `group_orchestrator.group_members`: the roster's rows, normalised.
fn members(group: &Value, roots: &[String]) -> Vec<Fields> {
    let rows = group["group_members"].as_array().into_iter().flatten().enumerate();
    rows.filter(|(_, row)| row.is_object()).filter_map(|(i, row)| crate::api::chats::member(row, i, roots).as_object().cloned()).collect()
}

/// `group_get_lanes`: schema `lane_set/1` for the group's roster.
async fn group_get_lanes(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let Some(group) = group(&api, &text(args.get("group_id"))).await else { return Ok(refused("Not a group chat".into())) };
    let env = env(&api).await?;
    let mut out = Fields::from_iter([("ok".to_string(), json!(true))]);
    if let Value::Object(view) = lanes::lane_set_view(&pystr(&group["id"]), &members(&group, &env.roots)) {
        out.extend(view);
    }
    Ok(Value::Object(out))
}

/// `group_check_lane`: the lane editor's dry run, normalised globs and overlaps.
async fn group_check_lane(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    check_lane(&api, &args).await
}

async fn check_lane(api: &Api, args: &Fields) -> Result<Value, String> {
    let no = |err: String| json!({"ok": false, "errors": [err], "warnings": [], "normalized": null});
    let Some(group) = group(api, &text(args.get("group_id"))).await else { return Ok(no("Not a group chat".into())) };
    let env = env(api).await?;
    let lane = match lanes::normalize_lane(&env, args.get("write_allowed").unwrap_or(&Value::Null)) {
        Ok(lane) => lane,
        Err(err) => return Ok(no(err)),
    };
    let mid = text(args.get("member_conv_id")).trim().to_string();
    Ok(match lanes::check_lane_set(&env, &proposed(&members(&group, &env.roots), &mid, lane.clone())) {
        Ok((errors, warnings)) => json!({"ok": errors.is_empty(), "normalized": lane, "errors": errors, "warnings": warnings}),
        Err(err) => no(err),
    })
}

/// `{member: lane}` as Python's dict: one entry per id where it first appears, the last
/// row's lane; the member's new lane in its place, or last when it is new.
fn proposed(members: &[Fields], mid: &str, lane: Option<Vec<String>>) -> Vec<(String, Option<Vec<String>>)> {
    let mut out: Vec<(String, Option<Vec<String>>)> = Vec::new();
    let mut put = |id: String, lane: Option<Vec<String>>| match out.iter_mut().find(|(k, _)| *k == id) {
        Some(row) => row.1 = lane,
        None => out.push((id, lane)),
    };
    for m in members {
        put(text(m.get("member_conv_id")), lanes::stored_lane(m.get("write_allowed")));
    }
    put(mid.to_string(), lane);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proposed_lane_set_is_pythons_dict() {
        let rows: Vec<Fields> = [json!({"member_conv_id": "a", "write_allowed": ["x/**"]}), json!({"member_conv_id": "b", "write_allowed": null}), json!({"member_conv_id": "a", "write_allowed": []})]
            .iter().map(|v| v.as_object().unwrap().clone()).collect();
        let got = proposed(&rows, "b", Some(vec!["y/**".into()]));
        assert_eq!(got, vec![("a".to_string(), Some(vec![])), ("b".to_string(), Some(vec!["y/**".to_string()]))]);
        assert_eq!(proposed(&rows, "c", None).last(), Some(&("c".to_string(), None)));
    }
}
