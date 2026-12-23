//! Who is writing files right now (`frontend/ui_web/live_agent_runs.py`): the coding
//! agent of the one live run, so a disk edit it makes (Claude Code's Edit) is pinned to
//! that ducky and not to "You".
//!
//! ponytail: one live writer, used only while it is the only run. With two or more live (a
//! team), a disk edit can't be pinned to one, and the file watcher books it as the person's
//! ("You"). The live watcher is Python's (`human_watch._watch_writer`, see `files/watch.rs`);
//! this copy is reached by the parity probe only. Upgrade both together: map run id → writer
//! and match an edit by the files each run's turn reports (`TurnFileChanges`).
//!
//! The run ids a chat page shows as live are `agent/turn/state.rs::live_run_ids`; this
//! keeps its own set, fed by the runner's start and end (`add` / `discard`).

use std::collections::BTreeSet;
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::{json, Map, Value};

use crate::store::pyjson::{float, pystr};

/// An agent's Edit lands on disk before its run is journaled: its writes still count as
/// the run's this long after it stops.
pub const GRACE_S: f64 = 90.0;

#[derive(Debug, Default)]
pub struct Writers {
    ids: BTreeSet<String>,
    writer: Option<Map<String, Value>>,
    run_id: String,
    until: f64,
}

impl Writers {
    /// `add_live_run_id`.
    pub fn add(&mut self, run_id: &str) {
        let rid = run_id.trim();
        if !rid.is_empty() {
            self.ids.insert(rid.to_string());
        }
    }

    /// `set_live_writer`: remember who runs, so its disk edits are not "You".
    pub fn set_writer(&mut self, run_id: &str, writer: Option<&Value>) {
        let rid = run_id.trim();
        if rid.is_empty() {
            return;
        }
        self.add(rid);
        let mut payload = writer.and_then(Value::as_object).cloned().unwrap_or_default();
        payload.insert("run_id".into(), json!(rid));
        payload.entry("source").or_insert_with(|| json!("agent"));
        self.writer = Some(payload);
        self.run_id = rid.to_string();
        self.until = 0.0;
    }

    /// `recent_agent_writer`: the live run's writer, or the one that just finished.
    pub fn recent(&self, now: f64) -> Option<Value> {
        let writer = self.writer.as_ref()?;
        if self.ids.iter().any(|id| *id != self.run_id) {
            return None;
        }
        let live = self.ids.contains(&self.run_id);
        (live || (self.until != 0.0 && now <= self.until)).then(|| Value::Object(writer.clone()))
    }

    /// `discard_live_run_id`: the run ended at `at`.
    pub fn discard(&mut self, run_id: &str, at: f64) {
        let rid = run_id.trim();
        if rid.is_empty() {
            return;
        }
        self.ids.remove(rid);
        if rid == self.run_id {
            self.until = at + GRACE_S;
        }
    }
}

pub static LIVE: LazyLock<Mutex<Writers>> = LazyLock::new(Mutex::default);

fn live() -> std::sync::MutexGuard<'static, Writers> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn add_live_run_id(run_id: &str) {
    live().add(run_id);
}

pub fn set_live_writer(run_id: &str, writer: Option<&Value>) {
    live().set_writer(run_id, writer);
}

pub fn recent_agent_writer() -> Option<Value> {
    live().recent(crate::store::now())
}

pub fn discard_live_run_id(run_id: &str) {
    live().discard(run_id, crate::store::now());
}

/// The parity probe: `steps` on fresh state, `["add", id]`, `["set", id, writer]`,
/// `["discard", id, at]`, `["recent", now]`; each `recent` answer in order.
pub fn replay(steps: &Value) -> Vec<Value> {
    let mut w = Writers::default();
    let mut out = Vec::new();
    for step in steps.as_array().into_iter().flatten() {
        let arg = |i: usize| step.get(i).map(pystr).unwrap_or_default();
        let at = |i: usize| step.get(i).and_then(float).unwrap_or_default();
        match step.get(0).and_then(Value::as_str).unwrap_or_default() {
            "add" => w.add(&arg(1)),
            "set" => w.set_writer(&arg(1), step.get(2)),
            "discard" => w.discard(&arg(1), at(2)),
            "recent" => out.push(w.recent(at(1)).unwrap_or(Value::Null)),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_live_writer_and_its_grace() {
        let steps = json!([
            ["recent", 0], ["set", " r1 ", {"name": "Coder"}], ["recent", 1],
            ["add", "r2"], ["recent", 2], ["discard", "r2", 3], ["recent", 3],
            ["discard", "r1", 10], ["recent", 100], ["recent", 100.5],
        ]);
        let writer = json!({"name": "Coder", "run_id": "r1", "source": "agent"});
        assert_eq!(replay(&steps), vec![Value::Null, writer.clone(), Value::Null, writer.clone(), writer, Value::Null]);
    }
}
