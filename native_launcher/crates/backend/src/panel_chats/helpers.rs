//! Quick helpers: the small look-up agents a Claude Code turn sends (the `anthropic` plugin's
//! `quick_helper.py`). The plugin tells each one's start, steps and end as `helper` events;
//! kept here is who works now: for how many may, for the page (the chat's count, the sidebar,
//! the cards) and for Stop. A turn's helpers leave with its end; its saved reply keeps them.
//!
//! A helper calls Ducky's tools over a connection of its own, which only reads
//! (`mcp::gates::helper_refusal`).

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::plugins::sidecar::Sidecar;

/// At once for one chat, and in all of Ducky: each one uses the person's Claude limits.
const PER_CHAT: usize = 3;
const IN_ALL: usize = 6;
/// The one kind that may start (`quick_helper.NAME`).
const KIND: &str = "quick-helper";
/// An allowed start that never told of itself (the turn was stopped first) holds its place this long.
const PROMISED: Duration = Duration::from_secs(30);
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// One chat's running turn.
#[derive(Default)]
struct Turn {
    run_id: String,
    /// Call id -> when its start was allowed, until its helper tells of itself.
    promised: HashMap<String, Instant>,
    /// Each helper as the plugin told it last, oldest first.
    helpers: Vec<Value>,
}

impl Turn {
    fn working(&self) -> usize {
        self.helpers.iter().filter(|helper| helper["state"] == "working").count()
    }

    fn busy(&self) -> usize {
        self.working() + self.promised.values().filter(|allowed| allowed.elapsed() < PROMISED).count()
    }
}

static TURNS: LazyLock<Mutex<HashMap<String, Turn>>> = LazyLock::new(Mutex::default);

fn turns() -> MutexGuard<'static, HashMap<String, Turn>> {
    TURNS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Claude Code's question before it starts a helper (`ducky_permission_prompt` for its `Agent`
/// tool), answered without a card: a quick helper may start while few work. What the agent
/// asked for beside the task is dropped, so the helper keeps its small model and the agent
/// waits for the answer instead of being woken for each one.
pub fn may_start(conv_id: &str, asked: &Value) -> Value {
    answer(&mut turns(), conv_id, asked)
}

fn answer(turns: &mut HashMap<String, Turn>, conv_id: &str, asked: &Value) -> Value {
    let deny = |message: &str| json!({"behavior": "deny", "message": message});
    let input = &asked["input"];
    if input["subagent_type"] != KIND {
        return deny("Only a `quick-helper` can start here, and it only looks things up. For bigger work use Ducky's own agents: ducky_spawn_chat for one, ducky_swarm_create for a team.");
    }
    let in_all: usize = turns.values().map(Turn::busy).sum();
    let turn = turns.entry(conv_id.to_string()).or_default();
    if turn.busy() >= PER_CHAT {
        return deny("Three quick helpers already work for this chat. Wait for one of their answers, or look this up yourself.");
    }
    if in_all >= IN_ALL {
        return deny("Six quick helpers already work in Ducky, which is all that may at once. Look this up yourself, or try again in a minute.");
    }
    turn.promised.insert(asked["tool_use_id"].as_str().unwrap_or_default().to_string(), Instant::now());
    json!({"behavior": "allow", "updatedInput": {
        "description": input["description"], "prompt": input["prompt"], "subagent_type": KIND, "run_in_background": false,
    }})
}

/// A `helper` event: one started, made a step or ended.
pub fn note(event: &Value) {
    let text = |key: &str| event[key].as_str().unwrap_or_default();
    let (helper, mut turns) = (&event["helper"], turns());
    let turn = turns.entry(text("conv_id").to_string()).or_default();
    if turn.run_id != text("run_id") {
        turn.run_id = text("run_id").to_string();
        turn.helpers.clear();
    }
    turn.promised.remove(helper["call_id"].as_str().unwrap_or_default());
    match turn.helpers.iter_mut().find(|known| known["id"] == helper["id"]) {
        Some(known) => *known = helper.clone(),
        None => turn.helpers.push(helper.clone()),
    }
}

/// The chat's turn ended, and its helpers with it.
pub fn end_run(conv_id: &str) {
    turns().remove(conv_id);
}

/// How many helpers work for the chat now.
pub fn working(conv_id: &str) -> usize {
    turns().get(conv_id).map_or(0, Turn::working)
}

/// `list_helpers`: `{conv_id: [helper]}` for a page that was not there for their events.
pub(super) async fn list_helpers(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    let turns = turns();
    let rows = turns.iter().filter(|(_, turn)| !turn.helpers.is_empty()).map(|(conv_id, turn)| (conv_id.clone(), json!(turn.helpers)));
    Ok(Value::Object(rows.collect()))
}

/// `stop_helper`: the person ended one. Its agent hears it and goes on; so do the others.
pub(super) async fn stop_helper(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let host = crate::plugins::pool().map(|pool| &pool.shared);
    Ok(json!({"ok": stop_on(host, &json!({"conv_id": args.get("conv_id"), "helper_id": args.get("helper_id")})).await}))
}

async fn stop_on(host: Option<&Arc<Sidecar>>, asked: &Value) -> bool {
    // A host that is not running runs no turn: never start one to ask.
    let Some(host) = host.filter(|host| host.running()) else { return false };
    host.call("stop_helper", asked.clone(), STOP_LIMIT).await.is_ok_and(|answer| answer["stopped"] == true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(turns: &mut HashMap<String, Turn>, conv: &str, call: &str) -> Value {
        answer(turns, conv, &json!({"tool_name": "Agent", "tool_use_id": call, "input": {"description": "Look", "prompt": "Look, please",
            "subagent_type": "quick-helper", "model": "opus", "run_in_background": true, "isolation": "worktree"}}))
    }

    #[test]
    fn a_few_helpers_may_work_at_once_each_on_ducky_s_own_terms() {
        let mut turns = HashMap::new();
        assert_eq!(ask(&mut turns, "a", "c1")["updatedInput"], json!({"description": "Look", "prompt": "Look, please", "subagent_type": "quick-helper", "run_in_background": false}));
        // Three questions in one message come before any helper told of itself.
        assert_eq!([ask(&mut turns, "a", "c2"), ask(&mut turns, "a", "c3")].map(|a| a["behavior"].clone()), [json!("allow"), json!("allow")]);
        let fourth = ask(&mut turns, "a", "c4");
        assert!(fourth["behavior"] == "deny" && fourth["message"].as_str().unwrap().starts_with("Three quick helpers"), "{fourth}");
        for call in ["d1", "d2", "d3"] {
            assert_eq!(ask(&mut turns, "b", call)["behavior"], "allow");
        }
        assert!(ask(&mut turns, "c", "e1")["message"].as_str().unwrap().starts_with("Six quick helpers"));
        // A start nobody heard of again gives its place back.
        turns.get_mut("b").unwrap().promised.values_mut().for_each(|allowed| *allowed -= PROMISED);
        assert_eq!(ask(&mut turns, "c", "e2")["behavior"], "allow");
    }

    #[test]
    fn no_other_kind_of_helper_starts() {
        let mut turns = HashMap::new();
        for kind in [json!("fork"), json!("general-purpose"), Value::Null] {
            let refused = answer(&mut turns, "a", &json!({"tool_name": "Agent", "input": {"subagent_type": kind, "prompt": "x"}}));
            assert!(refused["behavior"] == "deny" && refused["message"].as_str().unwrap().contains("ducky_spawn_chat"), "{refused}");
        }
        assert!(turns.is_empty());
    }

    #[tokio::test]
    async fn the_page_reads_who_works_until_the_turn_ends() {
        let conv = format!("helpers-{}", crate::api::uuid4());
        let tell = |run: &str, id: &str, state: &str| note(&json!({"type": "helper", "conv_id": conv, "run_id": run, "helper": {"id": id, "call_id": format!("c-{id}"), "state": state}}));
        let asked = json!({"tool_use_id": "c-h1", "input": {"subagent_type": "quick-helper"}});
        assert_eq!(may_start(&conv, &asked)["behavior"], "allow");
        tell("r1", "h1", "working");
        tell("r1", "h2", "working");
        tell("r1", "h1", "done");
        assert_eq!((working(&conv), turns()[&conv].busy()), (1, 1), "its place is taken by the helper itself, once");
        let dir = std::env::temp_dir().join(format!("ducky-helpers-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let listed = list_helpers(Arc::clone(&api), Map::new()).await.unwrap();
        assert_eq!(listed[&conv].as_array().unwrap().iter().map(|h| h["state"].clone()).collect::<Vec<_>>(), [json!("done"), json!("working")]);
        tell("r2", "h3", "working");
        assert_eq!(list_helpers(Arc::clone(&api), Map::new()).await.unwrap()[&conv].as_array().unwrap().len(), 1, "a new turn starts empty");
        end_run(&conv);
        assert_eq!(working(&conv), 0);
        assert!(list_helpers(api, Map::new()).await.unwrap().get(&conv).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stop_reaches_the_host_that_runs_the_turn() {
        use crate::plugins::sidecar::tests::fake_host;
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let host = Sidecar::new(fake_host(Arc::default(), Arc::default(), Arc::clone(&seen)), Arc::new(|_| {}));
        let asked = json!({"conv_id": "c", "helper_id": "h1"});
        assert!(!stop_on(Some(&host), &asked).await, "never started just to ask");
        host.start().unwrap();
        assert!(stop_on(Some(&host), &asked).await);
        let asked_for = seen.lock().unwrap().iter().find(|row| row["op"] == "stop_helper").cloned().unwrap();
        assert_eq!((&asked_for["helper_id"], &asked_for["conv_id"]), (&json!("h1"), &json!("c")));
        assert!(!stop_on(Some(&host), &json!({"conv_id": "c", "helper_id": "gone"})).await);
        assert!(!stop_on(None, &asked).await);
    }
}
