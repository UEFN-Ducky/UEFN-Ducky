//! The team keeper's real world (`team_keeper.py` `kept_plans`, `_member_chat` …
//! `_ask_person`). [`keeper::start_members`] takes a sync [`Team`], so the chats, runs and
//! replies are read first ([`World`]), what it did is logged, and [`keep_members`] carries
//! the log out after.
//!
//! Each `Team` method, against Python:
//! - `member_chat`: ported (archived chat or group lead = nobody; a group's lead works it).
//! - `waiting`: ported as "runs a turn now" (`RUNS`); the seat queue is the runner's.
//! - `work_blocked`: Hand-off: agent/turn — `automatic_work_blocked` (Stop, cooldowns,
//!   held chats live in the runner); false until then.
//! - `last_reply`: ported (`chat_rows.last_reply`, read before the dispatch).
//! - `wake`: ported, false when it runs; the task text waits as its next turn's message.
//!   Hand-off: agent/turn — a public start of an idle chat's turn (`run_message`).
//! - `inherit_lead`: ported (`note_started_by`).
//! - `resume`: Hand-off: agent/turn — `resume_by_user` (the runner's Stop set); logged only.
//! - `name`: ported (`ducky_name`, else title, else the id).
//! - `notice`: ported (`broker.notice`).
//! - `alert`: Hand-off: lib.rs — declare `pub mod notify`, then call `notify::alert`
//!   (level "ask", kind "chat"); logged only until then.
//! - `memory_names`: Hand-off: memory — `suggest_entries`; none until then.

use std::collections::{BTreeSet, HashMap};

use serde_json::{json, Value};

use super::broker;
use crate::agent::plans::store::list_plans;
use crate::agent::plans::team::all_chats;
use crate::agent::plans::tree::{flatten, nodes_of, s};
use crate::agent::turn::keeper::{start_members, Team, KEEPER};
use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::store::pyjson::{float, pystr, truthy};
use crate::tools::panel::permission::{note_started_by, Kv};

const FINISHED: [&str; 3] = ["finished", "completed", "archived"];
const DORMANT_S: f64 = 2.0 * 3600.0;

fn archived(chat: &Value) -> bool {
    s(&chat["folder_id"]).trim() == "archive"
}

fn open_steps(plan: &Value) -> i64 {
    plan["progress"]["pending"].as_i64().unwrap_or(0) + plan["progress"]["in_progress"].as_i64().unwrap_or(0)
}

/// `_team_leaders`: leads of a live group seating a live member besides its lead.
pub(super) fn team_leaders(chats: &[Value]) -> BTreeSet<String> {
    let live: BTreeSet<String> = chats.iter().filter(|c| !archived(c)).map(|c| s(&c["id"])).collect();
    let seated = |group: &Value, lead: &str| {
        group["group_members"].as_array().into_iter().flatten().any(|m| {
            let member = s(&m["member_conv_id"]);
            member != lead && live.contains(&member)
        })
    };
    chats
        .iter()
        .filter(|c| truthy(&c["is_group"]) && live.contains(&s(&c["id"])))
        .map(|g| (g, s(&g["leader_conv_id"]).trim().to_string()))
        .filter(|(g, lead)| !lead.is_empty() && seated(g, lead))
        .map(|(_, lead)| lead)
        .collect()
}

/// `kept_plans`: open, recently touched plans whose lead has a live team.
/// ponytail: the open project only; Python also scans the recent projects (one list of
/// plans either way, so only `project_root` differs).
pub async fn kept_plans(api: &Api, chats: &[Value], now: f64) -> Vec<Value> {
    let root = crate::api::settings::load(api).await.map(|st| pystr(st.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    if root.is_empty() {
        return Vec::new();
    }
    let dormant = |p: &Value| {
        let updated = float(&p["updated_at"]).unwrap_or(0.0);
        updated > 0.0 && now - updated > DORMANT_S
    };
    let live: Vec<Value> = list_plans(api, &root)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !matches!(s(&p["status"]).as_str(), "paused" | "finished" | "completed" | "archived") && open_steps(p) > 0 && !dormant(p))
        .collect();
    if live.is_empty() {
        return live;
    }
    let leaders = team_leaders(chats);
    let mut kept: Vec<Value> = live.into_iter().filter(|p| leaders.contains(&s(&p["chat_id"]))).collect();
    // `_spec(plan)`: the rows carry no description; the member's spec is the stored plan's.
    for p in &mut kept {
        // The stored doc, not `load_plan`: a load can save, and a save keeps its members again.
        if let Ok(Some(doc)) = crate::agent::plans::store::stored_plan(api, &s(&p["chat_id"])).await {
            for key in ["overview", "body_markdown"] {
                p[key] = doc.get(key).cloned().unwrap_or(Value::Null);
            }
        }
    }
    kept
}

/// The keeper's world, read before a dispatch; `log` is what the dispatch did, in the
/// shape of the keeper's parity probe (`["wake", member, text, new_section]` …).
#[derive(Default)]
pub struct World {
    pub chats: HashMap<String, Value>,
    pub running: BTreeSet<String>,
    pub replies: HashMap<String, (String, i64)>,
    pub log: Vec<Value>,
}

impl World {
    /// Every chat working an owner of these plans: the ones whose last reply is read.
    fn members(&mut self, plans: &[Value]) -> BTreeSet<String> {
        let owners: BTreeSet<String> = plans.iter().flat_map(|p| flatten(nodes_of(p)).into_iter().map(|n| s(&n["assignee"]))).collect();
        owners.iter().map(|o| self.member_chat(o, "")).filter(|m| !m.is_empty()).collect()
    }
}

impl Team for World {
    fn member_chat(&mut self, owner: &str, _: &str) -> String {
        let Some(conv) = self.chats.get(owner) else { return String::new() };
        if archived(conv) {
            return String::new();
        }
        if !truthy(&conv["is_group"]) {
            return owner.into();
        }
        let lead = s(&conv["leader_conv_id"]).trim().to_string();
        if self.chats.get(&lead).is_some_and(archived) {
            return String::new();
        }
        lead
    }
    fn waiting(&mut self, member: &str) -> bool {
        self.running.contains(member)
    }
    fn work_blocked(&mut self, _: &str) -> bool {
        false
    }
    fn last_reply(&mut self, member: &str) -> (String, i64) {
        self.replies.get(member).cloned().unwrap_or_default()
    }
    fn wake(&mut self, member: &str, text: &str, _: &str, new_section: bool) -> bool {
        if self.running.contains(member) {
            return false;
        }
        self.log.push(json!(["wake", member, text, new_section]));
        true
    }
    fn inherit_lead(&mut self, member: &str, lead: &str) {
        self.log.push(json!(["inherit", member, lead]));
    }
    fn resume(&mut self, member: &str) {
        self.log.push(json!(["resume", member]));
    }
    fn name(&mut self, member: &str) -> String {
        let chat = self.chats.get(member).cloned().unwrap_or_default();
        [s(&chat["ducky_name"]), s(&chat["title"])].into_iter().map(|n| n.trim().to_string()).find(|n| !n.is_empty()).unwrap_or_else(|| member.into())
    }
    fn notice(&mut self, member: &str, lead: &str, body: &str) {
        self.log.push(json!(["notice", member, lead, body]));
    }
    fn alert(&mut self, who: &str, status: &str, target: &str, detail: &str) {
        self.log.push(json!(["alert", who, status, target, detail]));
    }
    fn memory_names(&mut self, _: &Value, _: &str) -> Vec<String> {
        Vec::new()
    }
}

/// The world as it is now: every chat, the chats running a turn, the members' last replies.
async fn world(api: &Api, chats: Vec<Value>, plans: &[Value]) -> World {
    let mut world = World { chats: chats.into_iter().map(|c| (s(&c["id"]), c)).collect(), running: RUNS.running().into_iter().collect(), ..World::default() };
    let (Ok(who), Ok(rows)) = (api.repos.who().await, api.repos.chats().await) else { return world };
    for member in world.members(plans) {
        if let Ok(reply) = rows.last_reply(who.clone(), member.clone()).await {
            world.replies.insert(member, reply);
        }
    }
    world
}

/// Carry out what a dispatch logged.
async fn carry_out(api: &Api, log: &[Value]) {
    for row in log {
        let at = |i: usize| pystr(&row[i]);
        match row[0].as_str().unwrap_or_default() {
            "wake" => RUNS.queue_pending(&at(1), &at(2)),
            "inherit" => {
                let (rows, member, lead) = (Kv::open().await, at(1), at(2));
                let _ = tokio::task::spawn_blocking(move || note_started_by(&rows, &member, &lead)).await;
            }
            "notice" => {
                if let Ok(mail) = broker::shared(api).await {
                    let _ = mail.notice(&at(1), &at(2), &at(3), crate::store::now()).await;
                }
            }
            _ => {} // resume, alert: the Hand-offs above
        }
    }
}

/// After a plan save (`plan_updated`), and so after a newly seated member is assigned:
/// a finished plan's members are forgotten, then every kept plan's members start or wait.
/// ponytail: reads every chat on each save; a cached roster when saves get hot.
pub async fn keep_members(api: &Api, saved: &Value) {
    if FINISHED.contains(&s(&saved["status"]).trim().to_lowercase().as_str()) {
        KEEPER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).forget(&s(&saved["chat_id"]));
    }
    let (now, chats) = (crate::store::now(), all_chats(api).await);
    let plans = kept_plans(api, &chats, now).await;
    if plans.is_empty() {
        return;
    }
    let mut world = world(api, chats, &plans).await;
    let busy = world.running.clone();
    start_members(&plans, &busy, now, &mut world);
    carry_out(api, &world.log).await;
}

/// A deleted plan's members are forgotten (`_stored_finished`: a gone plan is finished).
pub fn forget(lead: &str) {
    KEEPER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).forget(lead);
}

/// The parity probe (`/__rs/agent/teams/keep`): the real kept plans and chats, with fake
/// agents (`running`, `replies`), dispatched on the app's keeper; nothing is carried out.
/// `fresh` = leads to forget first.
pub async fn probe(api: &Api, body: &Value) -> Value {
    for lead in body["fresh"].as_array().into_iter().flatten() {
        forget(&pystr(lead));
    }
    let now = float(&body["now"]).filter(|t| *t > 0.0).unwrap_or_else(crate::store::now);
    let chats = all_chats(api).await;
    let plans = kept_plans(api, &chats, now).await;
    let mut world = World { chats: chats.into_iter().map(|c| (s(&c["id"]), c)).collect(), ..World::default() };
    world.running = body["running"].as_array().into_iter().flatten().map(pystr).collect();
    for (member, reply) in body["replies"].as_object().into_iter().flatten() {
        world.replies.insert(member.clone(), (pystr(&reply[0]).trim().to_string(), reply[1].as_i64().unwrap_or(0)));
    }
    let busy = world.running.clone();
    let woke = start_members(&plans, &busy, now, &mut world);
    json!({"kept": plans.iter().map(|p| s(&p["chat_id"])).collect::<Vec<_>>(), "woke": woke, "log": world.log})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lead_alone_or_archived_has_no_team() {
        let chats = [
            json!({"id": "g", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": "lead"}, {"member_conv_id": "m"}]}),
            json!({"id": "m"}),
            json!({"id": "solo", "is_group": true, "leader_conv_id": "alone", "group_members": [{"member_conv_id": "alone"}, {"member_conv_id": "gone"}]}),
            json!({"id": "gone", "folder_id": "archive"}),
            json!({"id": "old", "is_group": true, "folder_id": "archive", "leader_conv_id": "x", "group_members": [{"member_conv_id": "m"}]}),
        ];
        assert_eq!(team_leaders(&chats), BTreeSet::from(["lead".to_string()]));
    }

    #[test]
    fn an_archived_seat_or_group_lead_works_nothing() {
        let mut world = World { chats: [
            ("m", json!({"id": "m"})),
            ("a", json!({"id": "a", "folder_id": "archive"})),
            ("g", json!({"id": "g", "is_group": true, "leader_conv_id": "m"})),
            ("h", json!({"id": "h", "is_group": true, "leader_conv_id": "a"})),
            ("k", json!({"id": "k", "is_group": true, "leader_conv_id": "missing"})),
        ].into_iter().map(|(k, v)| (k.to_string(), v)).collect(), ..World::default() };
        let got: Vec<String> = ["m", "a", "g", "h", "k", "nobody"].iter().map(|o| world.member_chat(o, "")).collect();
        assert_eq!(got, ["m", "", "m", "", "missing", ""]);
        world.running.insert("m".into());
        assert!(!world.wake("m", "go", "", false) && world.wake("x", "go", "", true));
        assert_eq!(world.log, [json!(["wake", "x", "go", true])]);
    }
}
