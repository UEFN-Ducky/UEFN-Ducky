//! The lead side of the team keeper (`team_keeper.py::tick` after `_dispatch_members`): a
//! lead is woken when nothing in its plan can move on its own (WAKE), once when only the
//! person or a new owner can move it (STUCK), and when its team stays busy without finishing
//! a step (STALL). Pure: [`Leads::tick`] returns what to do; `keep.rs` carries it out.
//!
//! ponytail: the parked mark is kept in memory only (Python saves it in `workspace_state`),
//! so an app restart gives a parked lead its 3 wakes again; persist it if that gets noisy.

use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

use crate::agent::turn::keeper::{moves, open_leaves, PERSON};
use crate::store::pyjson::pystr;

pub const IDLE_S: f64 = 120.0;
const MAX_WAIT_S: f64 = 3600.0;
const PARK_AFTER: u32 = 3;
pub const STALL_S: f64 = 20.0 * 60.0;
/// The keeper's tick (`keep.rs` runs [`Leads::tick`] this often).
const TICK_S: f64 = 60.0;

pub fn wake_text(open_steps: i64, minutes: i64) -> String {
    format!("[Ducky keeper] Nothing in your plan can move on its own: {open_steps} open steps and no agent running for {minutes} minutes. Decide in this turn: give open work an owner (a sub plan assigned to a member), add what a blocked member needs as a point for whoever can give it (with `after`), or ask the person with ducky_ask_user if only they can decide. Ducky starts the members itself: don't message them.")
}

pub fn stuck_text(rows: &str) -> String {
    format!("[Ducky keeper] Nothing in your plan can move until someone acts on these steps:\n{rows}\nGive an orphaned step a new owner (ducky_plan_update_node assignee) or cancel it with the reason; ask the person once with ducky_ask_user for what only they can do. This is the only notice: Ducky stays quiet until the plan changes.")
}

pub fn stall_text(minutes: i64, done: i64, total: i64) -> String {
    format!("[Ducky keeper] Your team has been working for {minutes} minutes and no plan step has finished ({done} of {total} done). Busy without finishing is a circle. Read the busy members' transcripts (ducky_agent_transcript) and fix the cause in the plan: split a point that is too big, change one that can't be done, or give a stuck member a fresh start (ducky_recycle_member); ask the person with ducky_ask_user if only they can decide it. Don't message members for status.")
}

/// What a tick decided.
#[derive(Debug, PartialEq)]
pub enum Act {
    /// Start the lead's turn with this text.
    Wake(String, String),
    /// Tell the person about this lead's team: (lead, status).
    Tell(String, String),
}

/// What the tick reads of the world.
pub struct Seen<'a> {
    /// Chats running a turn.
    pub busy: &'a BTreeSet<String>,
    /// Leads whose members Ducky is starting or continuing (the lead waits).
    pub movable: &'a BTreeSet<String>,
    /// Chats with a background run still going; "*" while any workflow run runs.
    pub jobs: &'a BTreeSet<String>,
    /// Lead → its members' chats.
    pub members: &'a HashMap<String, BTreeSet<String>>,
    /// Lead → owners of its BLOCKED members.
    pub blocked: &'a HashMap<String, BTreeSet<String>>,
    /// An owner whose chat or group is gone or archived.
    pub orphaned: &'a dyn Fn(&str) -> bool,
    /// A chat the person stopped.
    pub stopped: &'a dyn Fn(&str) -> bool,
    /// The number of the lead's last reply when it has a "BLOCKED: …" line: only the person
    /// or a plan change moves it.
    pub said_blocked: &'a dyn Fn(&str) -> Option<i64>,
}

#[derive(Clone, Debug, Default)]
struct Lead {
    quiet_since: f64,
    wakes: u32,
    next_wake: f64,
    moves: String,
    done: Option<i64>,
    progress_at: f64,
    next_stall: f64,
    /// (the BLOCKED reply's number, the plan's moves then): no wake while they stay the same.
    blocked: Option<(i64, String)>,
}

#[derive(Default)]
pub struct Leads {
    teams: HashMap<String, Lead>,
}

pub static LEADS: LazyLock<Mutex<Leads>> = LazyLock::new(Mutex::default);

/// The app keeper's state for this lead now ([`Leads::status`]).
pub fn keeper_status(lead: &str) -> Value {
    LEADS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).status(lead, crate::store::now())
}

fn count(plan: &Value, key: &str) -> i64 {
    plan["progress"][key].as_i64().unwrap_or(0)
}

/// `_stuck_steps`: every startable open step with why nobody can close it; empty when one can move.
fn stuck_rows(plan: &Value, blocked: Option<&BTreeSet<String>>, orphaned: &dyn Fn(&str) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    for (node, owner, _) in open_leaves(plan) {
        let why = if PERSON.contains(&owner.to_lowercase().as_str()) {
            "waits on the person"
        } else if !owner.is_empty() && blocked.is_some_and(|b| b.contains(&owner)) {
            "its member is BLOCKED"
        } else if !owner.is_empty() && orphaned(&owner) {
            "orphaned: its owner chat was deleted or archived"
        } else {
            return Vec::new();
        };
        out.push(format!("- `{}` {}: {why}", pystr(&node["id"]), pystr(&node["content"])));
    }
    out
}

/// `_team_context`'s detail lines: open steps, who works and who idles.
fn details(plan: &Value, members: &BTreeSet<String>, busy: &BTreeSet<String>) -> String {
    let open: Vec<String> = open_leaves(plan).iter().map(|(n, _, _)| format!("{} ({})", pystr(&n["content"]), pystr(&n["id"]))).collect();
    let join = |busy_side: bool| {
        let ids: Vec<&str> = members.iter().filter(|m| busy.contains(*m) == busy_side).map(String::as_str).collect();
        if ids.is_empty() { "none".to_string() } else { ids.join("; ") }
    };
    let open = if open.is_empty() { "see plan".to_string() } else { open.join("; ") };
    format!("\nOpen steps: {open}\nWorking: {} · Idle: {}", join(true), join(false))
}

impl Leads {
    /// A finished plan's lead is dropped.
    pub fn forget(&mut self, lead: &str) {
        self.teams.remove(lead);
    }

    /// No plan is kept: every lead's clocks start over when one is.
    pub fn clear(&mut self) {
        self.teams.clear();
    }

    /// `team_keeper.status`, the Plan bar's keeper pill: `off` (not kept: no team, paused,
    /// finished), `parked` (woken enough, waits for the plan to change), `waiting` (the team
    /// or a long job works: a tick just reset its quiet clock) or `watching`.
    pub fn status(&self, lead: &str, now: f64) -> Value {
        let Some(st) = self.teams.get(lead.trim()) else { return json!({"state": "off"}) };
        if st.wakes >= PARK_AFTER {
            return json!({"state": "parked"});
        }
        let busy = now - st.quiet_since < TICK_S * 1.5;
        json!({"state": if busy { "waiting" } else { "watching" }, "next_wake": st.next_wake.max(st.quiet_since + IDLE_S)})
    }

    /// One check over the kept plans. `lead_told` / `person_told` are the member keeper's.
    pub fn tick(&mut self, plans: &[Value], now: f64, seen: &Seen, lead_told: &HashMap<String, String>, person_told: &mut HashMap<String, String>) -> Vec<Act> {
        let live: BTreeSet<String> = plans.iter().map(|p| pystr(&p["chat_id"])).collect();
        self.teams.retain(|lead, _| live.contains(lead));
        let none = BTreeSet::new();
        let mut acts = Vec::new();
        for plan in plans {
            let lead = pystr(&plan["chat_id"]);
            let st = self.teams.entry(lead.clone()).or_insert_with(|| Lead { quiet_since: now, ..Lead::default() });
            let done = count(plan, "completed");
            if st.done.is_none_or(|was| done > was) {
                st.done = Some(done);
                st.progress_at = now;
                st.next_stall = 0.0;
            }
            let members = seen.members.get(&lead).unwrap_or(&none);
            let mut team = members.clone();
            team.insert(lead.clone());
            let team_busy: BTreeSet<&String> = team.iter().filter(|c| seen.busy.contains(*c)).collect();
            let plan_moves = moves(plan);
            // Dec 9 2026: a lead that ended on BLOCKED (its tools were gone) was woken every
            // 2 to 5 minutes for an hour. It waits now until the person writes or a step moves.
            // Keyed on the reply: once a step moved, that same reply never holds it again.
            if let Some(reply) = (seen.said_blocked)(&lead) {
                match &st.blocked {
                    Some((seen_reply, _)) if *seen_reply == reply => {}
                    _ => st.blocked = Some((reply, plan_moves.clone())),
                }
                if st.blocked.as_ref().is_some_and(|(_, at)| *at == plan_moves) {
                    st.quiet_since = now;
                    continue;
                }
            }
            let long_job = seen.jobs.contains("*") || team.iter().any(|c| seen.jobs.contains(c));
            if long_job {
                st.progress_at = now; // a release or a workflow run is not a circle
            }
            if !team_busy.is_empty() || long_job {
                st.quiet_since = now;
                if team_busy.iter().any(|c| **c != lead) {
                    st.wakes = 0; // the team works again: drop the backoff
                    st.next_wake = 0.0;
                }
                // A circle is members working without finishing: the lead's own turn (waiting
                // on the person's answer, say) is not one.
                let members_busy = team_busy.iter().any(|c| **c != lead);
                if members_busy && !long_job && now - st.progress_at >= STALL_S && now >= st.next_stall && !(seen.stopped)(&lead) {
                    let minutes = ((now - st.progress_at) / 60.0) as i64;
                    let total = ["pending", "in_progress", "completed", "cancelled"].iter().map(|k| count(plan, k)).sum();
                    acts.push(Act::Wake(lead.clone(), stall_text(minutes, done, total) + &details(plan, members, seen.busy)));
                    acts.push(Act::Tell(lead.clone(), format!("No plan step finished in {minutes} minutes of work.")));
                    st.next_stall = now + STALL_S;
                }
                continue;
            }
            if seen.movable.contains(&lead) {
                st.quiet_since = now; // Ducky is starting or continuing its members: the lead waits
                continue;
            }
            if lead_told.get(&lead) == Some(&plan_moves) {
                // A block went to the lead and its turn ended without a plan change: only the
                // person can move the team now. Tell them once.
                if now - st.quiet_since >= IDLE_S && person_told.get(&lead) != Some(&plan_moves) {
                    person_told.insert(lead.clone(), plan_moves.clone());
                    acts.push(Act::Tell(lead.clone(), "Your team is waiting on you: a member is blocked.".into()));
                }
                continue;
            }
            if st.moves != plan_moves {
                st.moves = plan_moves;
                st.wakes = 0; // a step moved: the next quiet spell wakes it again
                st.next_wake = 0.0;
            }
            let stuck = stuck_rows(plan, seen.blocked.get(&lead), seen.orphaned);
            let limit = if stuck.is_empty() { PARK_AFTER } else { 1 };
            if st.wakes >= limit || (seen.stopped)(&lead) || now - st.quiet_since < IDLE_S || now < st.next_wake {
                continue;
            }
            let minutes = ((now - st.quiet_since) / 60.0) as i64;
            let text = if stuck.is_empty() { wake_text(count(plan, "pending") + count(plan, "in_progress"), minutes) } else { stuck_text(&stuck.join("\n")) };
            acts.push(Act::Wake(lead.clone(), text + &details(plan, members, seen.busy)));
            st.wakes = if st.wakes + 1 >= limit { PARK_AFTER } else { st.wakes + 1 };
            // A wake that starts no work waits longer each time: 2, 4, 8 … 60 minutes.
            st.next_wake = now + (IDLE_S * 2f64.powi(st.wakes as i32 - 1)).min(MAX_WAIT_S);
            st.quiet_since = now;
        }
        acts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan(owner: &str) -> Value {
        json!({"chat_id": "lead", "id": "p", "status": "open", "progress": {"pending": 1, "completed": 1},
            "nodes": [{"id": "a", "content": "Done", "status": "completed"},
                      {"id": "b", "content": "Approve", "status": "pending", "assignee": owner}]})
    }

    fn run(leads: &mut Leads, p: &Value, now: f64, busy: &[&str]) -> Vec<Act> {
        run_said(leads, p, now, busy, false)
    }

    fn run_said(leads: &mut Leads, p: &Value, now: f64, busy: &[&str], said_blocked: bool) -> Vec<Act> {
        let busy: BTreeSet<String> = busy.iter().map(|s| s.to_string()).collect();
        let none = BTreeSet::new();
        let members = HashMap::from([("lead".to_string(), BTreeSet::from(["m".to_string()]))]);
        let said = move |_: &str| said_blocked.then_some(7);
        let seen = Seen { busy: &busy, movable: &none, jobs: &none, members: &members, blocked: &HashMap::new(), orphaned: &|_| false, stopped: &|_| false, said_blocked: &said };
        leads.tick(std::slice::from_ref(p), now, &seen, &HashMap::new(), &mut HashMap::new())
    }

    #[test]
    fn a_lead_that_said_blocked_waits_until_the_plan_moves() {
        let (mut leads, p) = (Leads::default(), plan(""));
        run_said(&mut leads, &p, 0.0, &[], true);
        for now in [130.0, 400.0, 1000.0, 5000.0] {
            assert!(run_said(&mut leads, &p, now, &[], true).is_empty(), "no wake at {now}");
        }
        // A step moved since it said BLOCKED: the next quiet spell wakes it again.
        let mut moved = p.clone();
        moved["nodes"][1]["status"] = json!("in_progress");
        run_said(&mut leads, &moved, 5100.0, &[], true);
        assert_eq!(woke(&run_said(&mut leads, &moved, 5300.0, &[], true)).len(), 1);
    }

    #[test]
    fn the_lead_alone_in_a_long_turn_is_no_circle() {
        // Dec 9 2026: the lead waited 30 min on the person's answer and was told "busy without finishing".
        let (mut leads, p) = (Leads::default(), plan("m"));
        for now in [0.0, 1200.0, 2400.0, 3600.0] {
            assert!(woke(&run(&mut leads, &p, now, &["lead"])).is_empty(), "no stall at {now}");
        }
    }

    fn woke(acts: &[Act]) -> Vec<&str> {
        acts.iter().filter_map(|a| if let Act::Wake(_, t) = a { Some(t.as_str()) } else { None }).collect()
    }

    #[test]
    fn person_step_wakes_the_lead_once() {
        let (mut leads, p) = (Leads::default(), plan("person"));
        assert!(run(&mut leads, &p, 0.0, &[]).is_empty());
        let acts = run(&mut leads, &p, 130.0, &[]);
        assert!(woke(&acts)[0].starts_with("[Ducky keeper] Nothing in your plan can move until someone acts"));
        assert!(woke(&acts)[0].contains("`b` Approve: waits on the person"));
        assert!(run(&mut leads, &p, 5000.0, &[]).is_empty());
    }

    #[test]
    fn unowned_work_wakes_with_backoff_then_parks() {
        let (mut leads, p) = (Leads::default(), plan(""));
        run(&mut leads, &p, 0.0, &[]);
        assert!(woke(&run(&mut leads, &p, 130.0, &[]))[0].starts_with("[Ducky keeper] Nothing in your plan can move on its own: 1 open steps"));
        assert!(run(&mut leads, &p, 200.0, &[]).is_empty()); // quiet only 70 s since the wake
        assert_eq!(woke(&run(&mut leads, &p, 400.0, &[])).len(), 1);
        assert_eq!(woke(&run(&mut leads, &p, 1000.0, &[])).len(), 1);
        assert!(run(&mut leads, &p, 9000.0, &[]).is_empty()); // parked after 3
        // A member working again drops the park.
        run(&mut leads, &p, 9100.0, &["m"]);
        assert_eq!(woke(&run(&mut leads, &p, 9300.0, &[])).len(), 1);
    }

    #[test]
    fn busy_team_with_no_finished_step_stalls_once_per_20_min() {
        let (mut leads, p) = (Leads::default(), plan("m"));
        run(&mut leads, &p, 0.0, &["m"]);
        assert!(run(&mut leads, &p, 600.0, &["m"]).is_empty());
        let acts = run(&mut leads, &p, 1200.0, &["m"]);
        assert!(woke(&acts)[0].contains("working for 20 minutes and no plan step has finished (1 of 2 done)"));
        assert!(acts.iter().any(|a| matches!(a, Act::Tell(_, _))));
        assert!(run(&mut leads, &p, 1300.0, &["m"]).is_empty());
    }

    #[test]
    fn the_plan_bar_pill_reads_off_waiting_watching_then_parked() {
        let (mut leads, p) = (Leads::default(), plan(""));
        assert_eq!(leads.status("lead", 0.0)["state"], "off");
        run(&mut leads, &p, 0.0, &["m"]);
        assert_eq!(leads.status("lead", 30.0)["state"], "waiting");
        let watching = leads.status(" lead ", 100.0);
        assert_eq!((watching["state"].as_str(), watching["next_wake"].as_f64()), (Some("watching"), Some(IDLE_S)));
        for now in [130.0, 400.0, 1000.0] {
            run(&mut leads, &p, now, &[]);
        }
        assert_eq!(leads.status("lead", 1100.0)["state"], "parked");
    }

    #[test]
    fn movable_or_long_job_keeps_the_lead_quiet() {
        let (mut leads, p) = (Leads::default(), plan(""));
        let (busy, none) = (BTreeSet::new(), BTreeSet::new());
        let jobs = BTreeSet::from(["m".to_string()]);
        let members = HashMap::from([("lead".to_string(), BTreeSet::from(["m".to_string()]))]);
        let seen = Seen { busy: &busy, movable: &none, jobs: &jobs, members: &members, blocked: &HashMap::new(), orphaned: &|_| false, stopped: &|_| false, said_blocked: &|_| None };
        for now in [0.0, 200.0, 2000.0] {
            assert!(leads.tick(std::slice::from_ref(&p), now, &seen, &HashMap::new(), &mut HashMap::new()).is_empty());
        }
    }
}
