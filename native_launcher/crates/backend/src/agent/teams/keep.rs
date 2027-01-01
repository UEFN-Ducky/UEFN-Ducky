//! The team keeper's real world (`team_keeper.py` `kept_plans`, `_member_chat` …
//! `_ask_person`). [`keeper::start_members`] takes a sync [`Team`], so the chats, runs and
//! replies are read first ([`World`]), what it did is logged, and [`keep_members`] carries
//! the log out after.
//!
//! Each `Team` method, against Python:
//! - `member_chat`: ported (archived chat or group lead = nobody; a group's lead works it).
//! - `waiting`: ported as "runs a turn now" (`RUNS`) or waits in the seat queue.
//! - the start a `wake` logs goes through the seat queue (`panel_chats::seat_queue`): first
//!   turns in waves, under the card's "Run at once" cap.
//! - `work_blocked`: ported as the person's Stop (`RUNS.stopped_by_person`); a chat on a
//!   used-up login is busy until it is free ([`super::login_hold`]).
//! - `last_reply`: ported (`chat_rows.last_reply`, read before the dispatch).
//! - `wake`: ported, false when it runs; an idle chat starts its turn (`start_seat`).
//! - `inherit_lead`: ported (`note_started_by`).
//! - `resume`: ported (`RUNS.resume_by_person`).
//! - `name`: ported (`ducky_name`, else title, else the id).
//! - `notice`: ported (`broker.notice`).
//! - `alert`: ported (`notify::alert`, level "ask", kind "chat").
//! - `memory_names`: ported (`suggest_entries`, then the `team-workflow/` notes) on each
//!   plan's project memory, read before the dispatch ([`memory_of`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::broker;
use super::lead_wake::{Act, Seen, LEADS};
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
/// The keeper's tick (`team_keeper._TICK_S`): a dispatch skipped at a turn's end or a plan
/// save is never final.
const TICK_S: u64 = 60;
static TICKING: AtomicBool = AtomicBool::new(false);
/// A plan was saved or a turn ended: the ticker makes a pass now. Any number of asks during a
/// pass are one more pass after it.
static SOON: tokio::sync::Notify = tokio::sync::Notify::const_new();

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

/// The lead, every owner and each owning group's lead: the chats that can work a plan.
fn team_chats(plan: &Value, chats: &[Value]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = flatten(nodes_of(plan)).into_iter().map(|n| s(&n["assignee"])).filter(|o| !o.is_empty()).collect();
    out.insert(s(&plan["chat_id"]));
    let leads: Vec<String> = chats.iter().filter(|c| truthy(&c["is_group"]) && out.contains(&s(&c["id"]))).map(|g| s(&g["leader_conv_id"])).collect();
    out.extend(leads);
    out
}

/// `kept_plans`: open, recently touched plans whose lead has a live team. A plan untouched
/// for [`DORMANT_S`] is dormant only while none of its chats runs a turn or a background job
/// (`active`): a 3-hour test run saves no plan, and its team must not be dropped.
/// ponytail: the open project only; Python also scans the recent projects (one list of
/// plans either way, so only `project_root` differs).
pub async fn kept_plans(api: &Api, chats: &[Value], now: f64, active: &BTreeSet<String>) -> Vec<Value> {
    let root = crate::api::settings::load(api).await.map(|st| pystr(st.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    if root.is_empty() {
        return Vec::new();
    }
    let dormant = |p: &Value| {
        let updated = float(&p["updated_at"]).unwrap_or(0.0);
        let touched = updated.max(super::login_hold::awake_at(&s(&p["chat_id"])));
        updated > 0.0 && now - touched > DORMANT_S && !active.contains("*") && team_chats(p, chats).is_disjoint(active)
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
    /// Chats the person stopped.
    pub stopped: BTreeSet<String>,
    /// Chats with a live background run (terminal command or sandbox program).
    pub jobs: BTreeSet<String>,
    /// Each kept plan's project memory, by its lead's chat id.
    pub memory: HashMap<String, Vec<Value>>,
    pub log: Vec<Value>,
    /// Each woken member's whole task (the lead's spec and its points): a member past its
    /// size limit starts fresh with it.
    pub tasks: HashMap<String, String>,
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
    fn work_blocked(&mut self, member: &str) -> bool {
        self.stopped.contains(member)
    }
    fn last_reply(&mut self, member: &str) -> (String, i64) {
        self.replies.get(member).cloned().unwrap_or_default()
    }
    fn wake(&mut self, member: &str, text: &str, task: &str, new_section: bool) -> bool {
        if self.running.contains(member) {
            return false;
        }
        self.log.push(json!(["wake", member, text, new_section]));
        self.tasks.insert(member.into(), task.into());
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
    fn memory_names(&mut self, plan: &Value, text: &str) -> Vec<String> {
        self.memory.get(&s(&plan["chat_id"])).map(|entries| crate::skills::memory::team_memory_names(entries, text)).unwrap_or_default()
    }
    fn has_job(&mut self, member: &str) -> bool {
        self.jobs.contains(member)
    }
}

/// The world as it is now: every chat, the chats running a turn, the members' last replies.
/// `held`: the chats that wait for their login.
async fn world(api: &Api, chats: Vec<Value>, plans: &[Value], held: BTreeSet<String>) -> World {
    // A seat waiting in the seat queue, or for its login, is busy, not idle: no second wake, no
    // lost try.
    let running = RUNS.running().into_iter().chain(crate::panel_chats::seat_queue::waiting_seats()).chain(held).collect();
    let mut world = World { chats: chats.into_iter().map(|c| (s(&c["id"]), c)).collect(), running, ..World::default() };
    world.stopped = world.chats.keys().filter(|c| RUNS.stopped_by_person(c)).cloned().collect();
    world.memory = memory_of(api, plans).await;
    let (Ok(who), Ok(rows)) = (api.repos.who().await, api.repos.chats().await) else { return world };
    // the leads' too: a lead that ended on BLOCKED: is not woken again (`lead_wake`)
    let leads = plans.iter().map(|p| s(&p["chat_id"]));
    for member in world.members(plans).into_iter().chain(leads) {
        if let Ok(reply) = rows.last_reply(who.clone(), member.clone()).await {
            world.replies.insert(member, reply);
        }
    }
    world
}

/// Each plan's project memory, by its lead (`memory_root(plan=…)`): the plan's own project,
/// else the open one. A read that fails names no notes, as Python's `except` does.
async fn memory_of(api: &Api, plans: &[Value]) -> HashMap<String, Vec<Value>> {
    let Ok(store) = api.repos.store().await else { return HashMap::new() };
    let open = crate::api::settings::load(api).await.map(|st| pystr(st.get("uefn_project_root")).trim().to_string()).unwrap_or_default();
    let mut out = HashMap::new();
    for plan in plans {
        let own = s(&plan["project_root"]).trim().to_string();
        let root = if own.is_empty() { open.clone() } else { own };
        if let Ok(entries) = crate::skills::memory::list_entries(store, &root).await {
            out.insert(s(&plan["chat_id"]), entries);
        }
    }
    out
}

/// How a woken member starts (`team_keeper._wake_member`): as it is, or — past its size
/// limit — fresh, with its whole task after the handoff.
#[derive(Debug, PartialEq)]
enum Start {
    Plain(String),
    Fresh { task: String, limit: i64 },
}

fn start_for(text: &str, task: &str, over: Option<(i64, i64)>) -> Start {
    match over {
        Some((_, limit)) => Start::Fresh { task: if task.trim().is_empty() { text } else { task }.to_string(), limit },
        None => Start::Plain(text.to_string()),
    }
}

/// A woken member's start through the seat queue: its size limit is read first (a step's
/// `Context:` line in its task, its chat's limit, the setting).
async fn wake_member(api: &Api, member: &str, text: &str, task: &str) {
    let over = crate::panel_chats::context_limit::member_over_limit(api, member, &json!(task)).await;
    match start_for(text, task, over) {
        Start::Plain(text) => crate::panel_chats::seat_queue::start_seat(member, &text),
        Start::Fresh { task, limit } => crate::panel_chats::seat_queue::start_seat_fresh(member, &task, limit),
    };
}

/// Carry out what a dispatch logged; `tasks` are the woken members' whole tasks.
async fn carry_out(api: &Api, log: &[Value], tasks: &HashMap<String, String>) {
    for row in log {
        let at = |i: usize| pystr(&row[i]);
        match row[0].as_str().unwrap_or_default() {
            "wake" => {
                let member = at(1);
                wake_member(api, &member, &at(2), tasks.get(&member).map_or("", String::as_str)).await;
            }
            "inherit" => {
                let (rows, member, lead) = (Kv::open().await, at(1), at(2));
                let _ = tokio::task::spawn_blocking(move || note_started_by(&rows, &member, &lead)).await;
            }
            "notice" => {
                if let Ok(mail) = broker::shared(api).await {
                    let _ = mail.notice(&at(1), &at(2), &at(3), crate::store::now()).await;
                }
            }
            "resume" => RUNS.resume_by_person(&at(1)),
            "alert" => {
                let alert = crate::notify::Alert { title: at(1), status: at(2), level: "ask".into(), kind: "chat".into(), target_id: at(3), detail: at(4) };
                crate::notify::alert(api, alert);
            }
            _ => {}
        }
    }
}

/// Chats with a background terminal command still running, and "*" while any workflow run
/// runs (`_long_job_chats`): their time is not idle and not a circle.
async fn long_jobs() -> BTreeSet<String> {
    let mut out = crate::terminals::manager::MANAGER.background_chats().await;
    let data_dir = crate::app_data_dir();
    let workflow = tokio::task::spawn_blocking(move || crate::workflows::runner::live_runs::runs(&data_dir, "").iter().any(|run| run["state"] == "started"));
    if workflow.await.unwrap_or(false) {
        out.insert("*".into());
    }
    out
}

/// After a plan save (`plan_updated`), and so after a newly seated member is assigned:
/// a finished plan's members are forgotten, then every kept plan's members start or wait.
/// The ticker makes that pass: a save holds its plan's lock, and with the pass inside it
/// every teammate's tick waited for all chats, plans and replies to be read (up to 12 s).
/// Without a ticker (a backend that serves no app) the pass runs here.
pub async fn keep_members(api: &Api, saved: &Value) {
    if FINISHED.contains(&s(&saved["status"]).trim().to_lowercase().as_str()) {
        forget(&s(&saved["chat_id"]));
    }
    if TICKING.load(Ordering::SeqCst) {
        SOON.notify_one();
    } else {
        keep(api).await;
    }
}

/// The ticker's next pass: true for the regular tick, false for one asked for.
async fn next_pass(tick: &mut tokio::time::Interval, soon: &tokio::sync::Notify) -> bool {
    tokio::select! {
        _ = tick.tick() => true,
        () = soon.notified() => false,
    }
}

/// One keeper pass: members start or continue, then a lead whose team can't move is woken.
/// Runs after a plan save, at a turn's end and every [`TICK_S`], one pass at a time.
/// ponytail: reads every chat on each pass; a cached roster when saves get hot.
pub async fn keep(api: &Api) {
    let (now, chats) = (crate::store::now(), all_chats(api).await);
    let jobs = long_jobs().await;
    let mut active: BTreeSet<String> = RUNS.running().into_iter().collect();
    active.extend(jobs.iter().cloned());
    let plans = kept_plans(api, &chats, now, &active).await;
    if plans.is_empty() {
        LEADS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
        return;
    }
    let held = super::login_hold::held(api, &chats).await;
    let teams: Vec<(String, BTreeSet<String>)> = plans.iter().map(|p| (s(&p["chat_id"]), team_chats(p, &chats))).collect();
    super::login_hold::keep_awake(teams.iter().map(|(lead, chats)| (lead.clone(), chats)), &held, now);
    let mut world = world(api, chats, &plans, held).await;
    world.jobs = jobs.iter().cloned().chain(crate::sandbox::programs::live_chats()).collect();
    let busy = world.running.clone();
    let members: HashMap<String, BTreeSet<String>> = plans.iter().map(|p| (s(&p["chat_id"]), world.members(std::slice::from_ref(p)))).collect();
    // Two seats of a Claude Pro login at a time, also when a whole team comes back after its limit.
    let seats: Vec<&Value> = members.values().flatten().filter_map(|id| world.chats.get(id)).collect();
    crate::panel_chats::seat_queue::set_small(super::small_plan::chats_on_one(api, &seats).await);
    let acts = {
        let mut keeper = KEEPER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let keeper = &mut *keeper;
        let (_, movable) = keeper.dispatch_members(&plans, &busy, now, &mut world);
        let blocked: HashMap<String, BTreeSet<String>> = plans.iter().map(|p| s(&p["chat_id"])).map(|lead| (lead.clone(), keeper.blocked_owners(&lead))).collect();
        let orphaned = |owner: &str| world.chats.get(owner).is_none_or(archived);
        let stopped = |chat: &str| world.stopped.contains(chat);
        let said_blocked = |lead: &str| world.replies.get(lead).filter(|(text, _)| !crate::agent::turn::keeper::blocked_reason(text).is_empty()).map(|(_, seq)| *seq);
        let seen = Seen { busy: &busy, movable: &movable, jobs: &jobs, members: &members, blocked: &blocked, orphaned: &orphaned, stopped: &stopped, said_blocked: &said_blocked };
        LEADS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).tick(&plans, now, &seen, &keeper.lead_told, &mut keeper.person_told)
    };
    // The runaway guard: each automatic start spends from its plan's budget.
    let budget = super::runaway::budget(api).await;
    let plan_of = |chat: &str| plans.iter().find(|p| s(&p["chat_id"]) == chat || members.get(&s(&p["chat_id"])).is_some_and(|m| m.contains(chat)));
    let mut parked = BTreeSet::new();
    let mut log = Vec::new();
    for row in std::mem::take(&mut world.log) {
        if row[0] == "wake" {
            if let Some(plan) = plan_of(&pystr(&row[1])) {
                let key = s(&plan["chat_id"]);
                if parked.contains(&key) || !super::runaway::allow(api, plan, budget).await {
                    parked.insert(key);
                    continue;
                }
            }
        }
        log.push(row);
    }
    carry_out(api, &log, &world.tasks).await;
    for act in acts {
        match act {
            Act::Wake(lead, text) => {
                if let Some(plan) = plan_of(&lead) {
                    let key = s(&plan["chat_id"]);
                    if parked.contains(&key) || !super::runaway::allow(api, plan, budget).await {
                        parked.insert(key);
                        continue;
                    }
                }
                crate::agent::turn::agents::start_chat(&lead, &text, "");
            }
            Act::Tell(lead, status) => {
                let title = world.name(&lead);
                crate::notify::alert(api, crate::notify::Alert { title, status, level: "info".into(), kind: "chat".into(), target_id: lead, detail: String::new() });
            }
        }
    }
}

/// A chat as the person knows it: its ducky's name, else its title, else its id.
fn chat_name(chats: &[Value], id: &str) -> String {
    let chat = chats.iter().find(|c| s(&c["id"]) == id).cloned().unwrap_or_default();
    [s(&chat["ducky_name"]), s(&chat["title"])].into_iter().map(|n| n.trim().to_string()).find(|n| !n.is_empty()).unwrap_or_else(|| id.into())
}

/// The owner's one notice for reports the lead never acted on (`_owner_report_notice`).
fn given_up_status(reports: &[Value], chats: &[Value]) -> String {
    let names: Vec<String> = reports.iter().map(|r| format!("{} ({})", chat_name(chats, &s(&r["from"])), s(&r["response_id"]))).collect();
    format!("These reports were sent again {} times and nothing was done with them: {}", broker::REPORT_TRIES, names.join("; "))
}

/// Reports a lead took and left unanswered go out again (`_retry_reports`); a lead that
/// works, waits for its seat or was stopped is left alone. Reports given up after their
/// last try tell the owner once.
async fn retry_reports(api: &Api) {
    let Ok(mail) = broker::shared(api).await else { return };
    let waiting: BTreeSet<String> = crate::panel_chats::seat_queue::waiting_seats().into_iter().collect();
    let busy = |lead: &str| RUNS.is_running(lead) || waiting.contains(lead) || RUNS.stopped_by_person(lead);
    let Ok(given_up) = mail.retry_reports(crate::store::now(), busy).await else { return };
    if given_up.is_empty() {
        return;
    }
    let chats = all_chats(api).await;
    for (lead, reports) in given_up {
        let alert = crate::notify::Alert {
            title: chat_name(&chats, &lead),
            status: given_up_status(&reports, &chats),
            level: "info".into(),
            kind: "chat".into(),
            target_id: lead,
            detail: String::new(),
        };
        crate::notify::alert(api, alert);
    }
}

/// The keeper's tick, once per backend (`team_keeper.start`): every [`TICK_S`] a pass over
/// the kept plans, so a member or lead left idle is picked up even when nothing else happens,
/// and the reports leads left unanswered go out again.
pub fn start_ticker(api: Arc<Api>) {
    if TICKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let api = Arc::downgrade(&api);
    // `SOON` keeps an ask that comes before the first pass.
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(TICK_S));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await; // the first tick is immediate: give the app a minute to settle
        loop {
            let regular = next_pass(&mut tick, &SOON).await;
            let Some(api) = api.upgrade() else { break };
            if regular {
                retry_reports(&api).await;
            }
            keep(&api).await;
        }
        TICKING.store(false, Ordering::SeqCst);
    });
}

/// A deleted plan's members are forgotten (`_stored_finished`: a gone plan is finished).
pub fn forget(lead: &str) {
    KEEPER.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).forget(lead);
    LEADS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).forget(lead);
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
    let plans = kept_plans(api, &chats, now, &BTreeSet::new()).await;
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
    fn team_chats_name_the_lead_owners_and_group_leads() {
        let plan = json!({"chat_id": "lead", "nodes": [{"id": "s", "assignee": "g", "children": [{"id": "a", "assignee": "m"}]}]});
        let chats = [json!({"id": "g", "is_group": true, "leader_conv_id": "gl"}), json!({"id": "m"})];
        let got = team_chats(&plan, &chats);
        assert_eq!(got, BTreeSet::from(["lead", "g", "gl", "m"].map(String::from)));
        // A dormant plan stays kept while one of these chats runs.
        assert!(!got.is_disjoint(&BTreeSet::from(["gl".to_string()])));
    }

    #[test]
    fn the_owner_reads_who_reported_what_was_given_up() {
        let chats = [json!({"id": "m1", "ducky_name": " Builder "}), json!({"id": "m2", "title": "Tests"})];
        let reports = [json!({"from": "m1", "response_id": "r1"}), json!({"from": "m2", "response_id": "r2"}), json!({"from": "gone", "response_id": "r3"})];
        assert_eq!(given_up_status(&reports, &chats), "These reports were sent again 3 times and nothing was done with them: Builder (r1); Tests (r2); gone (r3)");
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

    #[test]
    fn a_seat_whose_steps_all_wait_starts_when_the_last_one_is_finished_or_cancelled() {
        use crate::agent::turn::keeper::Keeper;
        let step = |id: &str, after: Value| json!({"id": id, "content": id, "status": "pending", "after": after, "children": []});
        for end in ["completed", "cancelled"] {
            let mut plan = json!({"id": "p", "chat_id": "lead", "title": "Ship", "status": "open", "nodes": [
                {"id": "build", "content": "Build", "status": "pending", "assignee": "m1", "children": [step("b1", json!([])), step("b2", json!([]))]},
                {"id": "docs", "content": "Docs", "status": "pending", "assignee": "m2", "children": [step("d1", json!(["b1"])), step("d2", json!(["b2", "b1"]))]},
            ]});
            let chats = ["lead", "m1", "m2"].map(|id| (id.to_string(), json!({"id": id})));
            let (mut keeper, mut world) = (Keeper::default(), World { chats: HashMap::from(chats), ..World::default() });
            let mut woken = |plan: &Value, now: f64| keeper.dispatch_members(std::slice::from_ref(plan), &BTreeSet::from(["m1".to_string()]), now, &mut world).0;
            assert!(woken(&plan, 0.0).is_empty(), "{end}: every step of m2 waits, m1 is at work");
            plan["nodes"][0]["children"][0]["status"] = json!(end);
            plan["nodes"][1]["children"][0]["after"] = json!(["b2"]);
            assert!(woken(&plan, 100.0).is_empty(), "{end}: one is still open");
            plan["nodes"][0]["children"][1]["status"] = json!(end);
            assert_eq!(woken(&plan, 200.0), ["m2"], "{end}");
        }
    }

    #[tokio::test]
    async fn asks_during_a_pass_are_one_more_pass_and_the_regular_tick_goes_on() {
        let soon = tokio::sync::Notify::new();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        assert!(next_pass(&mut tick, &soon).await); // the first tick is immediate
        for _ in 0..5 {
            soon.notify_one(); // five teammates tick a step while a pass runs
        }
        assert!(!next_pass(&mut tick, &soon).await, "asked for: it comes before the regular tick");
        assert!(next_pass(&mut tick, &soon).await, "nobody asked again: the next one is the regular tick");
    }

    #[test]
    fn a_member_out_of_startable_steps_goes_on_at_once_when_one_is_freed() {
        use crate::agent::turn::keeper::Keeper;
        let step = |id: &str, after: Value| json!({"id": id, "content": id, "status": "pending", "after": after, "children": []});
        let mut plan = json!({"id": "p", "chat_id": "lead", "title": "Ship", "status": "open", "nodes": [
            {"id": "build", "content": "Build", "status": "pending", "assignee": "m1", "children": [step("b1", json!([]))]},
            {"id": "docs", "content": "Docs", "status": "pending", "assignee": "m2", "children": [step("d1", json!([])), step("d2", json!(["b1"]))]},
        ]});
        let chats = ["lead", "m1", "m2"].map(|id| (id.to_string(), json!({"id": id})));
        let (mut keeper, mut world) = (Keeper::default(), World { chats: HashMap::from(chats), ..World::default() });
        let mut woken = |plan: &Value, busy: &[&str], now: f64| {
            let busy = busy.iter().map(ToString::to_string).collect();
            keeper.dispatch_members(std::slice::from_ref(plan), &busy, now, &mut world).0
        };
        assert_eq!(woken(&plan, &["m1"], 0.0), ["m2"]);
        assert!(woken(&plan, &["m1", "m2"], 5.0).is_empty(), "both work");
        plan["nodes"][1]["children"][0]["status"] = json!("completed");
        assert!(woken(&plan, &["m1"], 10.0).is_empty(), "m2 ended: its other step waits for b1");
        plan["nodes"][0]["children"][0]["status"] = json!("completed");
        assert_eq!(woken(&plan, &[], 12.0), ["m2"], "freed two seconds later: no 90 s hold");
    }

    #[test]
    fn a_members_task_names_its_projects_notes_and_none_without_notes() {
        let notes = vec![json!({"name": "signing", "description": "Plugin signing keys and the release signature", "private": false, "author": "", "subs": []})];
        let mut world = World { memory: HashMap::from([("lead".to_string(), notes)]), ..World::default() };
        let task = "Check the plugin signing before release";
        assert_eq!(world.memory_names(&json!({"chat_id": "lead"}), task), ["signing"]);
        // Another plan's project has no notes: no names.
        assert!(world.memory_names(&json!({"chat_id": "other"}), task).is_empty());
    }

    #[test]
    fn a_member_past_its_size_limit_starts_fresh_with_its_whole_task() {
        let mut world = World::default();
        assert!(world.wake("m", "Continue your sub plan.", "Your task: the sub plan\nContext: 200k", false));
        let task = world.tasks.get("m").cloned().unwrap_or_default();
        assert_eq!(task, "Your task: the sub plan\nContext: 200k"); // the keeper keeps the task for the wake
        // Over its limit: the handoff and a fresh session, then the whole task.
        assert_eq!(start_for("Continue your sub plan.", &task, Some((250_000, 200_000))), Start::Fresh { task: task.clone(), limit: 200_000 });
        // Under it, or with no limit set: woken as today, with the keeper's text.
        assert_eq!(start_for("Continue your sub plan.", &task, None), Start::Plain("Continue your sub plan.".into()));
        // No task kept (a probe's wake): the fresh start still has the text to go on.
        assert_eq!(start_for("go", " ", Some((9, 1))), Start::Fresh { task: "go".into(), limit: 1 });
        assert_eq!(crate::panel_chats::context_limit::step_limit(&json!(task)), 200_000);
    }
}
