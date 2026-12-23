//! Walk a workflow graph from its start and run its nodes (`backend/automations/runner.py`,
//! `code_node.py`, `code_approval.py`'s gate).
//!
//! A run is synchronous, on one blocking thread (`spawn_blocking`): steps run in wire
//! order, a data node runs the first time one of its values is pulled, loops and Run
//! workflow steps walk again inside the same run. Each run has a Stop flag in [`ACTIVE`];
//! every step boundary, every wait and the code sandbox look at it, so Stop ends a run
//! within ~50 ms of whatever is running.
//!
//! The node types of `nodes` and `code.js` run here; any other type goes to
//! [`steps::run_step`] (agents, tools, UEFN, media, plugins), which calls that service's
//! panel method or plugin op. Every run also has a file in [`live_runs`], so Stop from
//! any process reaches it, and a failed run sends its Failure alert ([`steps::on_failure`]).

mod artifacts;
pub mod code;
pub mod live_runs;
pub(crate) mod media;
mod seat;
pub mod steps;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::runtime::Handle;

use super::catalog::{node_specs, plugins, trigger_types};
use super::expr::{self, as_number, evaluate, Num};
use super::graph::{signature_of, text, BUILTIN_STARTERS};
use super::nodes::{self, expression_scope, named_rows, node_pins, payload_get, py_text, template, RETURN_KEY};
use super::store;
use crate::api::{uuid4, Api};
use crate::store::now;
use crate::store::pyjson::{dumps, pystr, truthy};

pub type Fields = Map<String, Value>;

pub const STOPPED: &str = "Stopped";
const BUDGET: &str = "step budget exceeded";
const MAX_STEPS: usize = 256;
const FOREACH_CAP: usize = 50;
const REPEAT_CAP: i64 = 10;
const WAIT_CAP_S: f64 = 120.0;
const CALL_DEPTH_CAP: usize = 8;
const INPUTS_CAP: usize = 16000;
const DATA_KIND: &str = "data";
const RUN_PLUMBING: [&str; 6] = ["caller_conv_id", "artifact_dir", "pipeline_run_id", "group_id", "group_folder_id", "files"];
const PERSON_KEYS: [&str; 2] = ["_person_started", "_spend_approved"];
const NOT_SHARED_BACK: [&str; 8] = [RETURN_KEY, "caller_conv_id", "artifact_dir", "pipeline_run_id", "group_id", "group_folder_id", "_person_started", "_spend_approved"];
const END_TYPES: [&str; 3] = ["pipeline.finish", "flow.end", "flow.output"];
const ACTION_TYPES: [&str; 28] = [
    "ducky.prompt", "ducky.spawn", "flow.wait", "flow.foreach", "flow.repeat", "flow.branch", "flow.choose", "tool.call", "pipeline.agent", "pipeline.finish", "flow.end", "flow.output",
    "workflow.call", "uefn.open_project", "uefn.launch", "uefn.close", "uefn.restart", "uefn.wait_ready", "uefn.wait_window", "uefn.check", "uefn.game.start", "uefn.game.stop",
    "uefn.player.wait", "uefn.log.expect", "fortnite.servers", "notify.message", "ui.spotlight", "code.js",
];

pub(super) type HeldTerminals = Arc<Mutex<Vec<String>>>;
pub(super) type TerminalStack = Arc<Mutex<Vec<HeldTerminals>>>;

struct ActiveRun {
    cancel: Arc<AtomicBool>,
    api: Option<Arc<Api>>,
    terminals: Option<TerminalStack>,
}

/// The runs of this process still going: workflow id → run id → its Stop handle.
static ACTIVE: LazyLock<Mutex<HashMap<String, HashMap<String, ActiveRun>>>> = LazyLock::new(Default::default);

fn active() -> std::sync::MutexGuard<'static, HashMap<String, HashMap<String, ActiveRun>>> {
    ACTIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `has_active_runs`.
pub fn has_active_runs() -> bool {
    active().values().any(|runs| !runs.is_empty())
}

/// `stop_workflow`: stop one run, or every run of the workflow, in whichever process runs
/// it. True when one was going.
pub fn stop(data_dir: &std::path::Path, workflow_id: &str, run_id: &str) -> bool {
    let elsewhere = live_runs::stop(data_dir, workflow_id.trim(), run_id);
    stop_here(workflow_id, run_id) || elsewhere
}

fn drain_tracked_terminals(stack: &TerminalStack) -> Vec<String> {
    let frames: Vec<HeldTerminals> = stack.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let mut ids = Vec::new();
    for frame in frames {
        let mut held = frame.lock().unwrap_or_else(|p| p.into_inner());
        ids.extend(held.drain(..));
    }
    ids
}

fn stop_here(workflow_id: &str, run_id: &str) -> bool {
    let to_kill: Vec<(Arc<Api>, Vec<String>)>;
    let found = {
        let runs = active();
        let matched: Vec<&ActiveRun> = runs.get(workflow_id.trim()).into_iter().flatten().filter(|(rid, _)| run_id.is_empty() || *rid == run_id).map(|(_, active)| active).collect();
        let mut kills = Vec::new();
        for entry in &matched {
            entry.cancel.store(true, Ordering::SeqCst);
            if let (Some(api), Some(stack)) = (&entry.api, &entry.terminals) {
                let ids = drain_tracked_terminals(stack);
                if !ids.is_empty() {
                    kills.push((api.clone(), ids));
                }
            }
        }
        to_kill = kills;
        !matched.is_empty()
    };
    for (api, ids) in to_kill {
        for sid in ids {
            crate::terminals::manager::MANAGER.release_workflow_terminal(&api, &sid, true);
        }
    }
    found
}

fn register_run(data_dir: &std::path::Path, wid: &str, run_id: &str, cancel: &Arc<AtomicBool>, api: Option<Arc<Api>>, terminals: Option<TerminalStack>) {
    live_runs::start(data_dir, wid, run_id);
    active().entry(wid.into()).or_default().insert(run_id.into(), ActiveRun { cancel: cancel.clone(), api, terminals });
}

/// A run that pushes no `workflow_run` end event (a code-node Test) still ends in its live
/// file: else the file says "started" for as long as Ducky runs and holds the update switch.
fn end_quiet_run(data_dir: &std::path::Path, wid: &str, run_id: &str, state: &str) {
    unregister(wid, run_id);
    live_runs::record(data_dir, &mut json!({"type": "workflow_run", "id": wid, "run": run_id, "state": state}));
}

fn unregister(wid: &str, run_id: &str) {
    let mut runs = active();
    if let Some(of) = runs.get_mut(wid) {
        of.remove(run_id);
        if of.is_empty() {
            runs.remove(wid);
        }
    }
}

/// Track a terminal opened by `ducky_terminal_open` in the active workflow/sub-workflow scope
/// and hold it in [`crate::terminals::manager::MANAGER`] so the idle reaper never closes it
/// mid-run. If an enclosing scope already owns `session_id` (e.g. reused), leave ownership there.
pub(super) fn track_terminal_in(stack: &TerminalStack, session_id: &str) {
    let sid = session_id.trim();
    if sid.is_empty() {
        return;
    }
    crate::terminals::manager::MANAGER.hold(sid);
    let frames = stack.lock().unwrap_or_else(|p| p.into_inner());
    let already_tracked = frames.iter().any(|frame| frame.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|id| id == sid));
    if already_tracked {
        return;
    }
    if let Some(top) = frames.last() {
        top.lock().unwrap_or_else(|p| p.into_inner()).push(sid.to_string());
    }
}

/// Intercept successful `ducky_terminal_open` tool outputs from `tool.call` and `code.js`.
pub(super) fn track_opened_terminal(stack: &TerminalStack, tool: &str, called: &Fields) {
    if tool != "ducky_terminal_open" || called.get("ok") != Some(&Value::Bool(true)) {
        return;
    }
    let sid = called
        .get("result")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !sid.is_empty() {
        track_terminal_in(stack, sid);
    }
}

/// Drop-safe scope for terminals opened during one workflow, sub-workflow, single-node, or
/// code-draft run. Releases holds and closes terminals on success, failure, panic, or Stop.
pub(super) struct TerminalScopeGuard {
    api: Arc<Api>,
    cancel: Arc<AtomicBool>,
    stack: TerminalStack,
    frame: HeldTerminals,
}

impl TerminalScopeGuard {
    fn enter(run: &Runner) -> Self {
        let frame = Arc::new(Mutex::new(Vec::new()));
        run.terminals.lock().unwrap_or_else(|p| p.into_inner()).push(frame.clone());
        Self { api: run.api.clone(), cancel: run.cancel.clone(), stack: run.terminals.clone(), frame }
    }
}

impl Drop for TerminalScopeGuard {
    fn drop(&mut self) {
        {
            let mut stack = self.stack.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pos) = stack.iter().rposition(|f| Arc::ptr_eq(f, &self.frame)) {
                stack.remove(pos);
            }
        }
        let ids: Vec<String> = {
            let mut held = self.frame.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut *held)
        };
        let cancelled = self.cancel.load(Ordering::SeqCst);
        for sid in ids {
            crate::terminals::manager::MANAGER.release_workflow_terminal(&self.api, &sid, cancelled);
        }
    }
}

// --------------------------------------------------------------------------- one run

/// What one run (and the workflows it runs) shares.
pub struct Runner {
    pub api: Arc<Api>,
    rt: Handle,
    pub cancel: Arc<AtomicBool>,
    pub specs: Fields,
    starters: HashSet<String>,
    /// Workflows running, outermost first (a Run workflow step adds one).
    pub stack: Vec<String>,
    /// Display names corresponding to `stack`, outermost first.
    pub workflow_names: Vec<String>,
    /// The (workflow, run) whose editor lights up the step running now.
    pub live: Option<(String, String)>,
    output_parents: Vec<(String, String, String)>,
    /// A person pressed play (or Test): their Custom code counts as reviewed.
    pub person: bool,
    /// The duckies this run seated (`_agent_seats`, plus the group they sit in).
    pub seats: Fields,
    /// `_RUN_CHAT`: the chat whose ducky started the run, from the caller's identity.
    pub run_chat: String,
    /// `_TYPED_ARGS`: the values typed into the Run workflow steps this run is inside.
    pub typed_args: Fields,
    /// Per-scope terminals opened via `ducky_terminal_open` (held and auto-closed on scope exit).
    pub(super) terminals: TerminalStack,
}

impl Runner {
    fn new(api: Arc<Api>, rt: Handle, person: bool) -> Runner {
        let found = rt.block_on(plugins(&api));
        let specs = node_specs(&found);
        let mut starters: HashSet<String> = super::catalog::BUILTIN.iter().filter(|n| n.get("role").and_then(Value::as_str) == Some("starter")).map(|n| text(n.get("type"))).collect();
        starters.extend(BUILTIN_STARTERS.iter().filter(|t| **t != "flow.input").map(|t| t.to_string()));
        starters.extend(trigger_types(&found));
        Runner { api, rt, cancel: Arc::new(AtomicBool::new(false)), specs, starters, stack: Vec::new(), workflow_names: Vec::new(), live: None, output_parents: Vec::new(), person, seats: Fields::new(), run_chat: String::new(), typed_args: Fields::new(), terminals: Arc::new(Mutex::new(Vec::new())) }
    }

    /// `_running_local`: the workflow running now is a Local one.
    pub fn running_local(&self) -> bool {
        self.stack.last().and_then(|wid| self.workflow(wid)).is_some_and(|wf| Some(text(wf["owner"].get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| store::LOCAL.into()) == store::LOCAL)
    }

    /// Current workflow display name ('' if none).
    pub fn current_workflow_name(&self) -> String {
        self.workflow_names.last().cloned().unwrap_or_default()
    }

    /// What a tool call this run makes now may skip the card for.
    pub fn grant(&self, typed_command: String) -> super::grants::Grant {
        super::grants::Grant { typed_command, run_chat: self.run_chat.clone(), workflow_name: self.current_workflow_name() }
    }

    /// Stop was pressed here, or in another process (its `.stop` file).
    pub fn cancelled(&self) -> bool {
        if self.cancel.load(Ordering::SeqCst) {
            return true;
        }
        let Some((wid, run_id)) = &self.live else { return false };
        let asked = live_runs::cancelled(self.api.repos.data_dir(), wid, run_id);
        if asked {
            self.cancel.store(true, Ordering::SeqCst);
        }
        asked
    }

    pub fn push(&self, mut event: Value) {
        live_runs::record(self.api.repos.data_dir(), &mut event);
        self.api.publish(vec![event]);
    }

    fn live_step(&self, node_id: &str, state: &str, came_from: &str, label: &str, error: &str) {
        let Some((wid, run_id)) = &self.live else { return };
        let mut event = json!({"type": "workflow_step", "id": wid, "run": run_id, "node": node_id, "state": state});
        if !came_from.is_empty() {
            event["from"] = json!(came_from);
        }
        if !label.is_empty() {
            event["label"] = json!(label);
        }
        if !error.is_empty() {
            event["error"] = json!(error.chars().take(300).collect::<String>());
        }
        self.push(event);
    }

    /// Where a Custom code step's log goes: its own card, and each Run workflow step it is inside.
    pub fn log_targets(&self, node_id: &str) -> Vec<(String, String, String)> {
        let mut out = self.output_parents.clone();
        if let Some((wid, run)) = &self.live {
            out.push((wid.clone(), run.clone(), node_id.into()));
        }
        out
    }

    pub fn workflow(&self, workflow_id: &str) -> Option<Value> {
        self.rt.block_on(store::runnable(&self.api, workflow_id))
    }

    pub fn block_on<F: std::future::Future>(&self, work: F) -> F::Output {
        self.rt.block_on(work)
    }

    fn signature(&self, workflow_id: &str) -> Option<Value> {
        if workflow_id.is_empty() {
            return None;
        }
        self.workflow(workflow_id).map(|wf| signature_of(wf["graph"]["nodes"].as_array().map(Vec::as_slice).unwrap_or_default()))
    }

    fn append_run(&self, workflow_id: &str, run: Value) {
        if let Err(why) = self.rt.block_on(store::append_run(&self.api, workflow_id, run)) {
            eprintln!("workflow run log not saved: {why}");
        }
    }
}

fn ok_of(step: &Value) -> bool {
    step.get("ok").is_none_or(truthy)
}

fn label_of(node: &Value) -> String {
    Some(text(node.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| text(node.get("type")))
}

fn state_of(step: &Value) -> &'static str {
    if ok_of(step) {
        "ok"
    } else if step.get("stopped").is_some_and(truthy) {
        "stopped"
    } else {
        "error"
    }
}

fn error_of(step: &Value) -> String {
    py_text(step.get("error").unwrap_or(&Value::Null))
}

fn failed_step(nid: &str, ntype: &str, label: &str, error: &str) -> Value {
    json!({"ok": false, "id": nid, "type": ntype, "label": label, "error": error})
}

fn graph_of(wf: &Value) -> (Fields, Vec<Value>) {
    let graph = &wf["graph"];
    let nodes = graph["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object() && n.get("id").is_some_and(truthy)).map(|n| (pystr(&n["id"]), n.clone())).collect();
    let edges = graph["edges"].as_array().into_iter().flatten().filter(|e| e.is_object()).cloned().collect();
    (nodes, edges)
}

// --------------------------------------------------------------------------- values on wires

/// `_Dataflow`: the values on data wires for one run of one graph.
pub struct Flow {
    pub nodes: Fields,
    pub edges: Vec<Value>,
    feeds: HashMap<String, HashMap<String, (String, String)>>,
    consumed: HashSet<String>,
    pub outputs: Fields,
    busy: HashSet<String>,
    /// Every step of the run, in the order it ran.
    pub order: Vec<Value>,
    pub warnings: Vec<String>,
    /// Run one node: a step it needs that never ran runs now.
    pub run_missing_steps: bool,
    pins: HashMap<String, Value>,
    signatures: HashMap<String, Option<Value>>,
}

impl Flow {
    pub fn new(nodes: Fields, edges: Vec<Value>) -> Flow {
        let mut feeds: HashMap<String, HashMap<String, (String, String)>> = HashMap::new();
        let mut consumed = HashSet::new();
        for e in edges.iter().filter(|e| text(e.get("kind")) == DATA_KIND) {
            let (target, source) = (pystr(&e["target"]), pystr(&e["source"]));
            feeds.entry(target).or_default().insert(pystr(&e["target_pin"]), (source.clone(), pystr(&e["source_pin"])));
            consumed.insert(source);
        }
        Flow { nodes, edges, feeds, consumed, outputs: Fields::new(), busy: HashSet::new(), order: Vec::new(), warnings: Vec::new(), run_missing_steps: false, pins: HashMap::new(), signatures: HashMap::new() }
    }

    fn pins(&mut self, run: &Runner, nid: &str) -> Value {
        if let Some(found) = self.pins.get(nid) {
            return found.clone();
        }
        let node = self.nodes.get(nid).cloned().unwrap_or_else(|| json!({}));
        let spec = run.specs.get(&text(node.get("type"))).cloned();
        let signatures = &mut self.signatures;
        let pins = node_pins(&node, spec.as_ref(), &mut |wid| signatures.entry(wid.to_string()).or_insert_with(|| run.signature(wid)).clone());
        self.pins.insert(nid.into(), pins.clone());
        pins
    }

    fn is_step(&mut self, run: &Runner, nid: &str) -> bool {
        self.pins(run, nid)["exec"] == Value::Bool(true)
    }

    fn data_nodes(&mut self, run: &Runner) -> Vec<String> {
        let ids: Vec<String> = self.nodes.keys().cloned().collect();
        ids.into_iter().filter(|nid| !self.is_step(run, nid)).collect()
    }

    fn name(&self, nid: &str) -> String {
        let node = self.nodes.get(nid).cloned().unwrap_or(Value::Null);
        [text(node.get("label")), text(node.get("type"))].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| nid.to_string())
    }

    /// The node's input values: from its wires, else what is set in its details.
    fn resolve(&mut self, run: &mut Runner, node: &Value, ctx: &mut Fields) -> Result<Fields, String> {
        let nid = pystr(&node["id"]);
        let set_here = node["config"]["inputs"].as_object().cloned().unwrap_or_default();
        let mut values = Fields::new();
        for pin in self.pins(run, &nid)["inputs"].as_array().cloned().unwrap_or_default() {
            let id = text(pin.get("id"));
            if let Some((source, source_pin)) = self.feeds.get(&nid).and_then(|f| f.get(&id)).cloned() {
                let value = self.pull(run, &source, &source_pin, ctx, &nid)?;
                values.insert(id, value);
            } else if let Some(raw) = set_here.get(&id) {
                values.insert(id, template(raw, ctx));
            } else if let Some(default) = pin.get("default") {
                values.insert(id, default.clone());
            }
        }
        Ok(values)
    }

    fn pull(&mut self, run: &mut Runner, nid: &str, pin: &str, ctx: &mut Fields, for_node: &str) -> Result<Value, String> {
        if let Some(outs) = self.outputs.get(nid) {
            return Ok(outs.get(pin).cloned().unwrap_or(Value::Null));
        }
        if !self.nodes.contains_key(nid) {
            return Ok(Value::Null);
        }
        if self.is_step(run, nid) && !self.run_missing_steps {
            self.warnings.push(format!("{} used {} before it ran, so it got nothing.", self.name(for_node), self.name(nid)));
            return Ok(Value::Null);
        }
        if !self.busy.insert(nid.to_string()) {
            return Err(format!("{} feeds itself through its wires.", self.name(nid)));
        }
        let step = self.run_data(run, nid, ctx);
        self.busy.remove(nid);
        if !ok_of(&step) {
            let why = Some(error_of(&step)).filter(|e| !e.is_empty()).unwrap_or_else(|| "failed".into());
            return Err(format!("{}: {why}", self.name(nid)));
        }
        Ok(self.outputs.get(nid).and_then(|o| o.get(pin)).cloned().unwrap_or(Value::Null))
    }

    fn run_data(&mut self, run: &mut Runner, nid: &str, ctx: &mut Fields) -> Value {
        let node = self.nodes[nid].clone();
        run.live_step(nid, "running", "", &self.name(nid), "");
        let step = match self.resolve(run, &node, ctx) {
            Err(why) => failed_step(nid, &text(node.get("type")), &self.name(nid), &why),
            Ok(inputs) => exec(run, &node, ctx, inputs),
        };
        self.order.push(step.clone());
        self.record(run, nid, &step, ctx);
        run.live_step(nid, state_of(&step), "", "", &error_of(&step));
        step
    }

    fn record(&mut self, run: &Runner, nid: &str, step: &Value, ctx: &mut Fields) {
        let outputs = match step.get("outputs") {
            Some(Value::Object(o)) => o.clone(),
            _ => {
                let result = step.get("result").and_then(Value::as_object).cloned().unwrap_or_default();
                let pins = self.pins(run, nid)["outputs"].as_array().cloned().unwrap_or_default();
                pins.iter().filter_map(|p| p.get("id").and_then(Value::as_str)).filter_map(|id| result.get(id).map(|v| (id.to_string(), v.clone()))).collect()
            }
        };
        if ok_of(step) {
            self.outputs.insert(nid.into(), Value::Object(outputs.clone()));
            if !ctx.get("nodes").is_some_and(Value::is_object) {
                ctx.insert("nodes".into(), json!({}));
            }
            if let Some(Value::Object(by_node)) = ctx.get_mut("nodes") {
                by_node.insert(nid.into(), Value::Object(outputs));
            }
        }
    }

    /// Data nodes whose values nobody pulled yet (a Preview, a generator on its own).
    fn run_sinks(&mut self, run: &mut Runner, ctx: &mut Fields) -> (bool, String) {
        for nid in self.data_nodes(run) {
            if self.outputs.contains_key(&nid) || self.consumed.contains(&nid) || run.cancelled() {
                continue;
            }
            let step = self.run_data(run, &nid, ctx);
            if !ok_of(&step) {
                let why = Some(error_of(&step)).filter(|e| !e.is_empty()).unwrap_or_else(|| "failed".into());
                return (false, format!("{}: {why}", self.name(&nid)));
            }
        }
        if run.cancelled() {
            (false, STOPPED.into())
        } else {
            (true, String::new())
        }
    }

    /// Each node's outputs for the panel: long text cut, file refs with a fresh link.
    fn summary(&self, data_dir: &std::path::Path) -> Value {
        Value::Object(self.outputs.iter().map(|(nid, outs)| (nid.clone(), Value::Object(outs.as_object().into_iter().flatten().map(|(p, v)| (p.clone(), preview_value(data_dir, v, 0))).collect()))).collect())
    }
}

use super::nodes::files::is_file_ref;

fn cut(text: &str, cap: usize) -> Value {
    if text.chars().count() <= cap {
        json!(text)
    } else {
        json!(text.chars().take(cap).collect::<String>() + "…")
    }
}

fn preview_value(data_dir: &std::path::Path, value: &Value, depth: usize) -> Value {
    if is_file_ref(value) {
        return nodes::files::with_url(data_dir, value);
    }
    match value {
        Value::String(s) => cut(s, 4000),
        Value::Array(items) => Value::Array(items.iter().take(50).map(|i| preview_value(data_dir, i, depth + 1)).collect()),
        Value::Object(_) if depth > 3 => json!("…"),
        Value::Object(fields) => Value::Object(fields.iter().take(50).map(|(k, v)| (k.clone(), preview_value(data_dir, v, depth + 1))).collect()),
        other => other.clone(),
    }
}

fn shrink(value: &Value, cap: usize, depth: usize) -> Value {
    if is_file_ref(value) {
        return value.clone();
    }
    match value {
        Value::String(s) => cut(s, cap),
        Value::Array(items) => Value::Array(items.iter().take(50).map(|i| shrink(i, cap, depth + 1)).collect()),
        Value::Object(_) if depth > 4 => json!("…"),
        Value::Object(fields) => Value::Object(fields.iter().take(50).map(|(k, v)| (k.clone(), shrink(v, cap, depth + 1))).collect()),
        other => other.clone(),
    }
}

/// `_bounded_inputs`: what a step ran with, for its run record: about 16 KB at most.
fn bounded_inputs(values: &Fields) -> Value {
    for cap in [4000, 1000, 200, 40] {
        let out = Value::Object(values.iter().map(|(k, v)| (k.clone(), shrink(v, cap, 0))).collect());
        if dumps(&out).chars().count() <= INPUTS_CAP {
            return out;
        }
    }
    Value::Object(values.keys().map(|k| (k.clone(), json!("…"))).collect())
}

// --------------------------------------------------------------------------- one step

/// `_exec_stoppable`: run one step; Stop wins over what it made; its record keeps the
/// input values it ran with.
fn exec(run: &mut Runner, node: &Value, ctx: &Fields, inputs: Fields) -> Value {
    let mut step = exec_node(run, node, ctx, inputs.clone());
    if run.cancelled() && !step.get("stopped").is_some_and(truthy) {
        step = json!({"ok": false, "stopped": true, "id": node.get("id"), "type": node.get("type"), "error": STOPPED});
    }
    step["inputs"] = bounded_inputs(&inputs);
    step
}

/// `float(cfg.get("seconds") or 0)`.
fn seconds(raw: Option<&Value>) -> Result<f64, String> {
    match raw {
        None => Ok(0.0),
        Some(v) if !truthy(v) => Ok(0.0),
        Some(Value::Bool(b)) => Ok(*b as i64 as f64),
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(0.0)),
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| format!("could not convert string to float: {}", crate::store::pyjson::repr(&json!(s)))),
        Some(other) => Err(format!("float() argument must be a string or a real number, not '{}'", if other.is_array() { "list" } else { "dict" })),
    }
}

/// `_repeat_tries`.
fn repeat_tries(cfg: &Fields) -> Result<i64, String> {
    let raw = cfg.get("max").cloned().unwrap_or(Value::Null);
    let raw = if raw.is_null() || raw == json!("") { json!(3) } else { raw };
    let whole = match as_number(&raw) {
        Num::I(i) => i,
        Num::F(f) if !f.is_finite() => return Err("Repeat until: Max tries must be a number.".into()),
        Num::F(f) => f.trunc() as i64,
    };
    Ok(whole.clamp(1, REPEAT_CAP))
}

/// `_foreach_items`.
fn foreach_items(ctx: &Fields, field: &str) -> Vec<Value> {
    match payload_get(ctx, if field.is_empty() { "cards" } else { field }) {
        Value::Null => Vec::new(),
        Value::Array(items) => items.into_iter().take(FOREACH_CAP).collect(),
        other => vec![other],
    }
}

/// `_apply_foreach_item`.
fn apply_foreach_item(ctx: &mut Fields, item: &Value) {
    ctx.insert("item".into(), item.clone());
    if let Value::Object(fields) = item {
        ctx.insert("card".into(), item.clone());
        if let Some(cid) = [fields.get("id"), fields.get("card_id")].into_iter().flatten().find(|v| truthy(v)) {
            ctx.insert("card_id".into(), cid.clone());
        }
        let art = fields.get("art").filter(|a| a.is_object()).cloned().unwrap_or_else(|| json!({}));
        let prompt = [fields.get("prompt"), art.get("prompt"), fields.get("name"), fields.get("description")].into_iter().flatten().find(|v| truthy(v));
        if let Some(prompt) = prompt {
            ctx.insert("prompt".into(), json!(pystr(prompt)));
        }
        return;
    }
    if !item.is_null() && item != &json!("") {
        ctx.insert("prompt".into(), json!(pystr(item)));
    }
}

fn exec_node(run: &mut Runner, node: &Value, ctx: &Fields, values: Fields) -> Value {
    let ntype = text(node.get("type"));
    let cfg = node.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut label = label_of(node);
    if ntype == "pipeline.finish" && (label == "Finish" || label == ntype) {
        label = "Return to user".into();
    } else if ntype == "start.chat" && (label == "Chat" || label == ntype) {
        label = "Chat input".into();
    }
    let stamp = |step: Fields| -> Value {
        let mut step = step;
        step.insert("id".into(), node.get("id").cloned().unwrap_or(Value::Null));
        step.insert("type".into(), json!(ntype));
        step.insert("label".into(), json!(label));
        Value::Object(step)
    };
    let refuse = |why: String| -> Value { stamp([("ok".to_string(), json!(false)), ("error".to_string(), json!(why))].into_iter().collect()) };
    if let Some(done) = nodes::run(&ntype, &cfg, &values, ctx) {
        return match done {
            Ok(step) => stamp(step),
            Err(why) => refuse(why),
        };
    }
    match ntype.as_str() {
        "code.js" => stamp(code::step(run, node, ctx, &values)),
        "flow.wait" => {
            let secs = match seconds(cfg.get("seconds")) {
                Ok(s) => s.clamp(0.0, WAIT_CAP_S),
                Err(why) => return refuse(why),
            };
            let until = Instant::now() + Duration::from_secs_f64(secs);
            while Instant::now() < until {
                if run.cancelled() {
                    return json!({"ok": false, "stopped": true, "id": node.get("id"), "type": ntype, "label": label, "error": STOPPED});
                }
                #[allow(clippy::disallowed_methods)] // a run is on its blocking thread (module doc)
                std::thread::sleep(Duration::from_millis(50).min(until.saturating_duration_since(Instant::now())));
            }
            stamp([("ok".to_string(), json!(true)), ("result".to_string(), json!({"waited": secs}))].into_iter().collect())
        }
        "flow.foreach" => {
            let field = Some(text(cfg.get("field"))).filter(|f| !f.is_empty()).unwrap_or_else(|| "cards".into());
            let count = foreach_items(ctx, &field).len();
            stamp([("ok".to_string(), json!(true)), ("result".to_string(), json!({"count": count, "field": field}))].into_iter().collect())
        }
        "flow.repeat" => match repeat_tries(&cfg) {
            Ok(tries) => stamp([("ok".to_string(), json!(true)), ("result".to_string(), json!({"max_tries": tries}))].into_iter().collect()),
            Err(why) => refuse(why),
        },
        "workflow.call" => {
            if let Some((wid, run_id)) = run.live.clone() {
                run.output_parents.push((wid, run_id, pystr(&node["id"])));
            }
            let mut step = call_workflow(run, &cfg, ctx, &values);
            if run.live.is_some() {
                run.output_parents.pop();
            }
            if ok_of(&Value::Object(step.clone())) {
                if let Some(returned) = step.get("result").and_then(|r| r.get("returned")).filter(|r| r.is_object()).cloned() {
                    step.insert("outputs".into(), returned);
                }
            }
            stamp(step)
        }
        _ => {
            if let Some(step) = steps::run_step(run, node, &ntype, &cfg, ctx, &values) {
                return stamp(step);
            }
            let spec = run.specs.get(&ntype).cloned();
            let triggered = text(ctx.get("_trigger_id")) == ntype;
            if !ntype.starts_with("start.") && !triggered && spec.is_none() {
                return refuse(format!("No plugin here runs this step ({ntype}). Install or turn on the plugin it comes from."));
            }
            if ntype.starts_with("start.") || !ACTION_TYPES.contains(&ntype.as_str()) {
                return stamp([("ok".to_string(), json!(true)), ("result".to_string(), Value::Object(ctx.clone()))].into_iter().collect());
            }
            refuse(format!("no handler for {ntype}"))
        }
    }
}

// --------------------------------------------------------------------------- walking

/// `_next_ids`: where a step's wires of this kind go (else its main wires).
fn next_ids(edges: &[Value], source: &str, kind: &str) -> Vec<String> {
    let from = |e: &&Value| pystr(&e["source"]) == source;
    if ["true", "false", "each", "done"].contains(&kind) {
        let specific: Vec<String> = edges.iter().filter(from).filter(|e| text(e.get("kind")) == kind).map(|e| pystr(&e["target"])).collect();
        if !specific.is_empty() || kind == "done" {
            return specific;
        }
    }
    edges.iter().filter(from).filter(|e| Some(text(e.get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| "main".into()) == "main").map(|e| pystr(&e["target"])).collect()
}

type Walked = (Vec<Value>, bool, String, usize);

fn walk(run: &mut Runner, flow: &mut Flow, ctx: &mut Fields, starts: &[String], stop_at: &str, mut seen: usize, origin: &str) -> Walked {
    let mut steps: Vec<Value> = Vec::new();
    let mut queue: VecDeque<String> = starts.iter().cloned().collect();
    let mut visited: HashSet<String> = HashSet::new();
    let mut came_from: HashMap<String, String> = if origin.is_empty() { HashMap::new() } else { starts.iter().map(|s| (s.clone(), origin.to_string())).collect() };
    let (mut ok, mut error) = (true, String::new());
    while seen < MAX_STEPS {
        let Some(nid) = queue.pop_front() else { break };
        if run.cancelled() {
            return (steps, false, STOPPED.into(), seen);
        }
        if nid.is_empty() || nid == stop_at {
            continue;
        }
        let Some(node) = flow.nodes.get(&nid).cloned() else { continue };
        if !visited.insert(nid.clone()) {
            continue;
        }
        seen += 1;
        let ntype = text(node.get("type"));
        let label = label_of(&node);
        run.live_step(&nid, "running", came_from.get(&nid).map(String::as_str).unwrap_or_default(), &label, "");
        let follow = |queue: &mut VecDeque<String>, came_from: &mut HashMap<String, String>, targets: Vec<String>| {
            for target in targets {
                came_from.entry(target.clone()).or_insert_with(|| nid.clone());
                queue.push_back(target);
            }
        };
        if ntype == "flow.foreach" {
            let cfg = node.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
            let field = Some(text(cfg.get("field"))).filter(|f| !f.is_empty()).unwrap_or_else(|| "cards".into());
            let items = foreach_items(ctx, &field);
            run.live_step(&nid, "ok", "", "", "");
            let mut each_step = json!({"ok": true, "id": nid, "type": ntype, "label": label, "result": {"count": items.len(), "field": field}});
            let (at_steps, at_order) = (steps.len(), flow.order.len());
            steps.push(each_step.clone());
            flow.order.push(each_step.clone());
            let each_ids = next_ids(&flow.edges, &nid, "each");
            let keep_going = expr::truthy(cfg.get("continue_on_error").unwrap_or(&Value::Null));
            let mut failed: Vec<Value> = Vec::new();
            for (index, item) in items.iter().enumerate() {
                apply_foreach_item(ctx, item);
                let (nested, n_ok, n_err, s) = walk(run, flow, ctx, &each_ids, &nid, seen, &nid);
                seen = s;
                steps.extend(nested);
                if !n_ok {
                    if keep_going && n_err != STOPPED && n_err != BUDGET && !run.cancelled() {
                        failed.push(json!({"index": index, "error": n_err}));
                        continue;
                    }
                    return (steps, false, n_err, seen);
                }
            }
            if keep_going {
                each_step["result"]["failed"] = json!(failed);
            }
            each_step["outputs"] = json!({"count": items.len(), "failed": failed});
            steps[at_steps] = each_step.clone();
            flow.order[at_order] = each_step.clone();
            flow.record(run, &nid, &each_step, ctx);
            follow(&mut queue, &mut came_from, next_ids(&flow.edges, &nid, "done"));
            continue;
        }
        if ntype == "flow.repeat" {
            let (nested, r_ok, r_err, s) = repeat(run, flow, ctx, &nid, &node, seen);
            seen = s;
            steps.extend(nested);
            if !r_ok {
                return (steps, false, r_err, seen);
            }
            follow(&mut queue, &mut came_from, next_ids(&flow.edges, &nid, "done"));
            continue;
        }
        if !flow.is_step(run, &nid) {
            continue; // a data node runs when its value is pulled, never along white wires
        }
        let step = match flow.resolve(run, &node, ctx) {
            Err(why) => failed_step(&nid, &ntype, &label, &why),
            Ok(inputs) => exec(run, &node, ctx, inputs),
        };
        flow.record(run, &nid, &step, ctx);
        flow.order.push(step.clone());
        steps.push(step.clone());
        run.live_step(&nid, state_of(&step), "", "", &error_of(&step));
        if !ok_of(&step) {
            ok = false;
            error = Some(error_of(&step)).filter(|e| !e.is_empty()).unwrap_or_else(|| "step failed".into());
            break;
        }
        if let Some(result) = step.get("result").and_then(Value::as_object).filter(|r| !r.is_empty()) {
            for (k, v) in result {
                if k != "ok" && !PERSON_KEYS.contains(&k.as_str()) {
                    ctx.insert(k.clone(), v.clone());
                }
            }
        }
        if END_TYPES.contains(&ntype.as_str()) || step.get("stop").is_some_and(truthy) {
            continue;
        }
        let kind = if step.get("branch").is_some_and(truthy) {
            "true"
        } else if step.get("branch").is_some() {
            "false"
        } else {
            "main"
        };
        follow(&mut queue, &mut came_from, next_ids(&flow.edges, &nid, kind));
    }
    if seen >= MAX_STEPS && !queue.is_empty() {
        return (steps, false, BUDGET.into(), seen);
    }
    (steps, ok, error, seen)
}

/// `_repeat`: run the each-wire, check Until, again until it says yes or the tries run out.
fn repeat(run: &mut Runner, flow: &mut Flow, ctx: &mut Fields, nid: &str, node: &Value, mut seen: usize) -> Walked {
    let cfg = node.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
    let label = Some(text(node.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| "Repeat until".into());
    let mut steps: Vec<Value> = Vec::new();
    let fail = |run: &Runner, flow: &mut Flow, mut steps: Vec<Value>, error: String, seen: usize| -> Walked {
        let step = json!({"ok": false, "id": nid, "type": "flow.repeat", "label": label, "error": error});
        steps.push(step.clone());
        flow.order.push(step);
        run.live_step(nid, "error", "", "", &error);
        (steps, false, error, seen)
    };
    let tries = match repeat_tries(&cfg) {
        Ok(t) => t,
        Err(why) => return fail(run, flow, steps, why, seen),
    };
    let each_ids = next_ids(&flow.edges, nid, "each");
    let before: HashSet<String> = flow.outputs.keys().cloned().collect();
    let (mut attempt, mut passed, mut last_error) = (0i64, false, String::new());
    while attempt < tries {
        attempt += 1;
        let made: Vec<String> = flow.outputs.keys().filter(|k| !before.contains(*k) && *k != nid).cloned().collect();
        for key in made {
            flow.outputs.remove(&key);
        }
        flow.outputs.insert(nid.into(), json!({"attempt": attempt, "passed": false}));
        ctx.insert("attempt".into(), json!(attempt));
        let (nested, n_ok, n_err, s) = walk(run, flow, ctx, &each_ids, nid, seen, nid);
        seen = s;
        steps.extend(nested);
        if n_err == STOPPED || run.cancelled() {
            return (steps, false, STOPPED.into(), seen);
        }
        if !n_ok && n_err == BUDGET {
            return (steps, false, n_err, seen);
        }
        last_error = if n_ok { String::new() } else { n_err };
        if !n_ok {
            continue;
        }
        match repeat_done(run, flow, ctx, nid, &cfg) {
            Ok(yes) => passed = yes,
            Err(why) => return fail(run, flow, steps, format!("Until: {why}"), seen),
        }
        if passed {
            break;
        }
    }
    run.live_step(nid, "ok", "", "", "");
    let mut result = json!({"attempts": attempt, "passed": passed, "max_tries": tries});
    if !last_error.is_empty() {
        result["last_error"] = json!(last_error);
    }
    let step = json!({"ok": true, "id": nid, "type": "flow.repeat", "label": label, "outputs": {"attempt": attempt, "passed": passed}, "result": result});
    steps.push(step.clone());
    flow.record(run, nid, &step, ctx);
    flow.order.push(step);
    for (k, v) in result.as_object().into_iter().flatten() {
        ctx.insert(k.clone(), v.clone());
    }
    (steps, true, String::new(), seen)
}

fn repeat_done(run: &mut Runner, flow: &mut Flow, ctx: &mut Fields, nid: &str, cfg: &Fields) -> Result<bool, String> {
    if let Some((source, pin)) = flow.feeds.get(nid).and_then(|f| f.get("until")).cloned() {
        if flow.is_step(run, &source) && !flow.outputs.contains_key(&source) {
            return Ok(false); // that step didn't run this pass (it went the other way)
        }
        return Ok(expr::truthy(&flow.pull(run, &source, &pin, ctx, nid)?));
    }
    let expression = text(cfg.get("expression")).trim().to_string();
    if !expression.is_empty() {
        return Ok(expr::truthy(&evaluate(&expression, &expression_scope(&Fields::new(), ctx))?));
    }
    Ok(false) // nothing to check: every try runs (Repeat N times)
}

// --------------------------------------------------------------------------- starts and triggers

/// `_node_matches_trigger`.
fn matches_trigger(node: &Value, trigger_id: &str, payload: &Fields) -> bool {
    let cfg = node.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
    if text(node.get("type")) != trigger_id && text(cfg.get("trigger_id")) != trigger_id {
        return false;
    }
    if payload.is_empty() {
        return true;
    }
    let blank = |v: &Value| v.is_null() || v == &json!("");
    for (key, raw) in &cfg {
        if key == "trigger_id" || blank(raw) {
            continue;
        }
        let have = payload.get(key);
        if raw.is_array() || have.is_some_and(Value::is_array) {
            let as_set = |v: &Value| -> HashSet<String> {
                match v {
                    Value::Array(items) => items.iter().filter(|x| !blank(x)).map(pystr).collect(),
                    other => [other].into_iter().filter(|x| !blank(x)).map(pystr).collect(),
                }
            };
            let want = as_set(raw);
            if want.is_empty() {
                continue;
            }
            match have {
                Some(have) if !want.is_disjoint(&as_set(have)) => continue,
                _ => return false,
            }
        }
        if let Some(have) = have {
            if pystr(have) != pystr(raw) {
                return false;
            }
        }
    }
    true
}

/// `_start_ids`.
fn start_ids(run: &Runner, flow: &mut Flow, trigger_id: &str, starter_id: &str, payload: &Fields) -> Vec<String> {
    if !starter_id.is_empty() && flow.nodes.contains_key(starter_id) {
        return vec![starter_id.into()];
    }
    if !trigger_id.is_empty() {
        return flow.nodes.iter().filter(|(_, n)| matches_trigger(n, trigger_id, payload)).map(|(id, _)| id.clone()).collect();
    }
    let incoming: HashSet<String> = flow.edges.iter().filter(|e| flow.nodes.contains_key(&pystr(&e["source"])) && text(e.get("kind")) != DATA_KIND).map(|e| pystr(&e["target"])).collect();
    let explicit: Vec<String> = flow.nodes.iter().filter(|(_, n)| run.starters.contains(&text(n.get("type")))).map(|(id, _)| id.clone()).collect();
    if !explicit.is_empty() {
        return explicit;
    }
    let ids: Vec<String> = flow.nodes.keys().filter(|id| !incoming.contains(*id)).cloned().collect();
    ids.into_iter().filter(|id| flow.is_step(run, id)).collect()
}

const PLAN_ORDER: [&str; 4] = ["main", "each", "true", "done"];

/// `_plan_steps`: the run's happy path for the calling chat's live card.
fn plan_steps(run: &Runner, flow: &mut Flow, starts: &[String]) -> Vec<Value> {
    fn visit(run: &Runner, flow: &mut Flow, nid: &str, seen: &mut HashSet<String>, out: &mut Vec<Value>, ends: &mut Vec<Value>) {
        if seen.contains(nid) || out.len() >= 80 {
            return;
        }
        seen.insert(nid.into());
        if flow.is_step(run, nid) {
            let ntype = text(flow.nodes.get(nid).and_then(|n| n.get("type")));
            let step = json!({"node": nid, "label": flow.name(nid), "type": ntype});
            if ntype == "flow.end" { ends.push(step) } else { out.push(step) }
        }
        let kind = |e: &Value| Some(text(e.get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| "main".into());
        let mut wires: Vec<Value> = flow.edges.iter().filter(|e| pystr(&e["source"]) == nid && PLAN_ORDER.contains(&kind(e).as_str())).cloned().collect();
        wires.sort_by_key(|e| PLAN_ORDER.iter().position(|k| *k == kind(e)).unwrap_or(0));
        for e in wires {
            visit(run, flow, &pystr(&e["target"]), seen, out, ends);
        }
    }
    let (mut seen, mut out, mut ends) = (HashSet::new(), Vec::new(), Vec::new());
    for start in starts {
        visit(run, flow, start, &mut seen, &mut out, &mut ends);
    }
    out.extend(ends);
    out.truncate(80);
    out
}

/// `_fill_labels`: step labels may name the run's inputs ("Plugin: {{plugin}}").
fn fill_labels(plan: Vec<Value>, nodes: &Fields, ctx: &Fields) -> Vec<Value> {
    let mut fields = Fields::new();
    for node in nodes.values().filter(|n| text(n.get("type")) == "flow.input") {
        for (name, row) in named_rows(node["config"].get("inputs")) {
            fields.insert(name, row.get("default").cloned().unwrap_or(Value::Null));
        }
    }
    fields.extend(ctx.iter().map(|(k, v)| (k.clone(), v.clone())));
    plan.into_iter()
        .map(|mut step| {
            let label = text(step.get("label"));
            if label.contains("{{") {
                step["label"] = json!(py_text(&template(&json!(label), &fields)));
            }
            step
        })
        .collect()
}

fn needs_review(steps: &[Value]) -> bool {
    steps.iter().any(|s| s.get("needs_review").is_some_and(truthy) || needs_review(s.get("substeps").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()))
}

/// `workflow_run_title`.
fn run_title(name: &str) -> String {
    let clean = name.trim();
    format!("Workflow: {}", if !clean.is_empty() && clean != "Untitled" { clean } else { "Unnamed workflow" })
}

/// `_announce_run`: the header's activity tray (a chat's own run shows in that chat).
fn announce_run(run: &Runner, wf: &Value, phase: &str, detail: &str, run_id: &str, chat: &str) {
    let wid = text(wf.get("id"));
    if wid.is_empty() || !chat.is_empty() {
        return;
    }
    run.push(json!({
        "type": "background_job", "id": format!("graph-run:{wid}:{run_id}"), "source": "workflow", "cancelable": phase == "working",
        "title": run_title(&text(wf.get("name"))), "detail": detail, "phase": phase,
    }));
    if phase == "done" || phase == "error" {
        run.push(json!({"type": "graphs_changed"}));
    }
}

fn short_id() -> String {
    uuid4().replace('-', "").chars().take(12).collect()
}

// --------------------------------------------------------------------------- whole runs

/// What starts a run (`run_workflow`'s arguments).
#[derive(Default)]
pub struct Start {
    pub trigger_id: String,
    pub payload: Fields,
    pub starter_id: String,
    pub prompt: String,
    pub files: Option<Value>,
    pub caller_conv_id: String,
    pub run_id: String,
    /// The chat whose ducky called, from the caller's identity (never a chat named in the
    /// call): its "Allow everything" covers the run's commands. '' for the panel.
    pub run_chat: String,
}

/// `_prepare_run_ctx`: a run started from a chat keeps its files in a folder of its own there.
fn own_folder(data_dir: &std::path::Path, ctx: &mut Fields, caller: &str) {
    if !caller.is_empty() && !ctx.get("artifact_dir").is_some_and(truthy) {
        let id = Some(text(ctx.get("pipeline_run_id"))).filter(|id| !id.is_empty()).unwrap_or_else(uuid4);
        ctx.insert("artifact_dir".into(), json!(artifacts::run_dir(data_dir, caller, &id)));
        ctx.insert("pipeline_run_id".into(), json!(id));
    }
    ctx.entry("files").or_insert_with(|| json!([]));
}

/// `run_workflow`: run one workflow to its end (or Stop) and log the run.
pub fn run_workflow(api: Arc<Api>, rt: Handle, workflow_id: &str, start: Start) -> Value {
    let mut ctx = start.payload;
    let asked: HashMap<&str, bool> = PERSON_KEYS.iter().map(|k| (*k, ctx.remove(*k).is_some_and(|v| truthy(&v)))).collect();
    let caller = Some(start.caller_conv_id.trim().to_string()).filter(|c| !c.is_empty()).unwrap_or_else(|| text(ctx.get("caller_conv_id")));
    let mut run = Runner::new(api, rt, asked["_person_started"] && caller.is_empty());
    run.run_chat = start.run_chat.trim().to_string();
    let Some(wf) = run.workflow(workflow_id) else { return json!({"ok": false, "error": store::NOT_FOUND, "steps": []}) };
    let wid = text(wf.get("id"));
    let (nodes, edges) = graph_of(&wf);
    let mut flow = Flow::new(nodes.clone(), edges);
    let starts = start_ids(&run, &mut flow, &start.trigger_id, &start.starter_id, &ctx);
    if starts.is_empty() && (!start.trigger_id.is_empty() || flow.data_nodes(&run).is_empty()) {
        return json!({"ok": false, "error": "No start found. Leave an input unconnected or choose a start node.", "steps": [], "id": wid});
    }
    if !start.prompt.is_empty() {
        ctx.insert("prompt".into(), json!(start.prompt));
    }
    if let Some(files) = start.files {
        ctx.insert("files".into(), files);
    }
    ctx.insert("caller_conv_id".into(), json!(caller));
    ctx.insert("workflow_name".into(), json!(text(wf.get("name"))));
    // Folders this workflow names (an Output root folder): its Agent steps may use them.
    let inputs: Vec<Value> = nodes.values().cloned().collect();
    ctx.insert("_run_folders".into(), json!(crate::agent_host::run_folders::named_folders(&inputs)));
    if !start.trigger_id.is_empty() {
        ctx.insert("_trigger_id".into(), json!(start.trigger_id));
    }
    own_folder(run.api.repos.data_dir(), &mut ctx, &caller);
    run.stack.push(wid.clone());
    run.workflow_names.push(text(wf.get("name")));
    let run_id = Some(start.run_id).filter(|r| !r.is_empty()).unwrap_or_else(short_id);
    run.live = Some((wid.clone(), run_id.clone()));
    register_run(run.api.repos.data_dir(), &wid, &run_id, &run.cancel, Some(run.api.clone()), Some(run.terminals.clone()));
    let started = now();
    announce_run(&run, &wf, "working", "Running", &run_id, &caller);
    let plan = fill_labels(plan_steps(&run, &mut flow, &starts), &nodes, &ctx);
    run.push(json!({"type": "workflow_run", "id": wid, "run": run_id, "state": "started", "conv": caller, "name": text(wf.get("name")), "plan": plan}));
    let (ok, error) = {
        let _terminal_scope = TerminalScopeGuard::enter(&run);
        let (_walked, mut ok, mut error, _seen) = if starts.is_empty() { (Vec::new(), true, String::new(), 0) } else { walk(&mut run, &mut flow, &mut ctx, &starts, "", 0, "") };
        if ok {
            (ok, error) = flow.run_sinks(&mut run, &mut ctx);
        }
        if !ok && !run.cancelled() {
            let ran: HashSet<String> = flow.order.iter().map(|st| text(st.get("id"))).collect();
            steps::on_failure(&run, &flow.nodes, &ran, &flow.order, &error, &ctx);
        }
        (ok, error)
    };
    let mut steps = flow.order.clone();
    if !flow.warnings.is_empty() {
        let joined = flow.warnings.join(" ");
        steps.push(json!({"ok": true, "label": "Note", "result": {"warnings": flow.warnings}, "warning": joined}));
    }
    unregister(&wid, &run_id);
    let stopped = run.cancelled();
    let mut end = json!({"type": "workflow_run", "id": wid, "run": run_id, "state": if stopped { "stopped" } else if ok { "done" } else { "error" }});
    if !error.is_empty() {
        end["error"] = json!(error);
    }
    run.push(end);
    let detail = if stopped { STOPPED.to_string() } else if ok { Some(error.clone()).filter(|e| !e.is_empty()).unwrap_or_else(|| "Finished".into()) } else { Some(error.clone()).filter(|e| !e.is_empty()).unwrap_or_else(|| "Failed".into()) };
    announce_run(&run, &wf, if ok || stopped { "done" } else { "error" }, &detail, &run_id, &caller);
    run.block_on(crate::api::usage_events::workflow_done(&run.api, ok, stopped, nodes.len() as i64));
    let node_outputs = flow.summary(run.api.repos.data_dir());
    let mut record = json!({"run": run_id, "started": started, "ended": now(), "ok": ok, "error": error, "trigger_id": start.trigger_id, "steps": steps, "node_outputs": node_outputs});
    let returned = ctx.get(RETURN_KEY).and_then(Value::as_object).cloned().unwrap_or_default();
    let title: String = expr::as_text(ctx.get("run_title").filter(|t| truthy(t)).or(returned.get("run_title")).unwrap_or(&Value::Null)).trim().chars().take(120).collect();
    if !title.is_empty() {
        record["title"] = json!(title);
    }
    run.append_run(&wid, record);
    let mut out = json!({
        "ok": ok, "error": error, "id": wid, "run": run_id, "steps": steps, "node_outputs": node_outputs,
        "conv_id": ctx.get("conv_id").cloned().unwrap_or(Value::Null),
        "files": ctx.get("files").filter(|f| truthy(f)).cloned().unwrap_or_else(|| json!([])),
        "text": ctx.get("text").filter(|t| truthy(t)).or(ctx.get("assistant_text").filter(|t| truthy(t))).cloned().unwrap_or_else(|| json!("")),
        "outputs": returned,
    });
    if !ok && needs_review(&steps) {
        out["needs_review"] = json!(true);
    }
    out
}

/// `_ended_failed`: why a called workflow that reached no Return ended failed, else "".
fn ended_failed(steps: &[Value], flow: &Flow) -> String {
    let mut last: Vec<(String, usize)> = Vec::new();
    for (index, step) in steps.iter().enumerate().filter(|(_, s)| text(s.get("type")) == "flow.repeat") {
        let id = pystr(&step["id"]);
        match last.iter_mut().find(|(k, _)| *k == id) {
            Some(entry) => entry.1 = index,
            None => last.push((id, index)),
        }
    }
    for (nid, index) in last {
        let step = &steps[index];
        let result = step.get("result").filter(|r| r.is_object()).cloned().unwrap_or_else(|| json!({}));
        let label = Some(text(step.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| "Repeat until".into());
        if result.get("last_error").is_some_and(truthy) {
            let bad = steps[..index].iter().rev().find(|s| !ok_of(s));
            let at = bad.map(|b| Some(text(b.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| text(b.get("type")))).unwrap_or(label);
            return format!("{at}: {}", py_text(&result["last_error"]));
        }
        let cfg = flow.nodes.get(&nid).and_then(|n| n.get("config")).cloned().unwrap_or_else(|| json!({}));
        let checked = flow.feeds.get(&nid).is_some_and(|f| f.contains_key("until")) || !text(cfg.get("expression")).trim().is_empty();
        if result.get("passed") == Some(&Value::Bool(false)) && checked {
            return format!("{label}: not passed after {} tries", py_text(&result["attempts"]));
        }
    }
    String::new()
}

/// `_call_workflow`: run another workflow like a function and merge what it returns.
fn call_workflow(run: &mut Runner, cfg: &Fields, payload: &Fields, wired: &Fields) -> Fields {
    let fail = |why: String| -> Fields { [("ok".to_string(), json!(false)), ("error".to_string(), json!(why))].into_iter().collect() };
    let wid = text(cfg.get("workflow_id")).trim().to_string();
    if wid.is_empty() {
        return fail("Choose the workflow to run.".into());
    }
    if run.stack.contains(&wid) {
        return fail("A workflow can't run itself, directly or through another workflow.".into());
    }
    if run.stack.len() >= CALL_DEPTH_CAP {
        return fail(format!("Workflows can run other workflows at most {CALL_DEPTH_CAP} deep."));
    }
    let Some(wf) = run.workflow(&wid) else { return fail("The workflow this node runs was deleted or isn't shared with you.".into()) };
    let name = Some(text(wf.get("name"))).filter(|n| !n.is_empty()).unwrap_or_else(|| wid.clone());
    let (nodes, edges) = graph_of(&wf);
    let has_return = nodes.values().any(|n| text(n.get("type")) == "flow.output");
    let mut flow = Flow::new(nodes, edges);
    let mut starts: Vec<String> = flow.nodes.iter().filter(|(_, n)| text(n.get("type")) == "flow.input").map(|(id, _)| id.clone()).collect();
    if starts.is_empty() {
        starts = start_ids(run, &mut flow, "", "", &Fields::new());
    }
    if starts.is_empty() && flow.data_nodes(run).is_empty() {
        return fail(format!("{name} has no start."));
    }
    let share = cfg.get("share").is_some_and(truthy);
    let mut ctx: Fields = if share {
        payload.iter().filter(|(k, _)| *k != RETURN_KEY).map(|(k, v)| (k.clone(), v.clone())).collect()
    } else {
        RUN_PLUMBING.iter().filter_map(|k| payload.get(*k).map(|v| (k.to_string(), v.clone()))).collect()
    };
    for (key, value) in cfg.get("args").and_then(Value::as_object).into_iter().flatten() {
        if !key.trim().is_empty() {
            ctx.insert(key.trim().into(), template(value, payload));
        }
    }
    ctx.extend(wired.iter().map(|(k, v)| (k.clone(), v.clone()))); // wired pins win over typed values
    for key in PERSON_KEYS {
        ctx.remove(key);
    }
    ctx.entry("files").or_insert_with(|| json!([]));
    // Read before the stack names the called workflow: typed into the caller.
    let args = cfg.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
    let typed = super::grants::typed_args(&args, wired, &run.typed_args, run.running_local());
    let outer_typed = std::mem::replace(&mut run.typed_args, typed);
    run.stack.push(wid.clone());
    run.workflow_names.push(text(wf.get("name")));
    let parent = run.live.clone();
    let run_id = short_id();
    run.live = Some((wid.clone(), run_id.clone()));
    let started = now();
    let (_walked, mut ok, mut error, _seen) = {
        let _terminal_scope = TerminalScopeGuard::enter(run);
        let (walked, mut ok, mut error, seen) = if starts.is_empty() { (Vec::new(), true, String::new(), 0) } else { walk(run, &mut flow, &mut ctx, &starts, "", 0, "") };
        if ok {
            (ok, error) = flow.run_sinks(run, &mut ctx);
        }
        (walked, ok, error, seen)
    };
    let steps = flow.order.clone();
    if ok && !ctx.contains_key(RETURN_KEY) && has_return {
        error = ended_failed(&steps, &flow);
        ok = error.is_empty();
    }
    run.live = parent.clone();
    run.stack.pop();
    run.workflow_names.pop();
    run.typed_args = outer_typed;
    let mut record = json!({"run": run_id, "started": started, "ended": now(), "ok": ok, "error": error, "trigger_id": "workflow.call", "steps": steps});
    if let Some((pw, pr)) = &parent {
        record["parent"] = json!({"workflow": pw, "run": pr});
    }
    run.append_run(&wid, record);
    if !ok {
        let mut out = fail(format!("{name}: {error}"));
        out.insert("substeps".into(), json!(steps));
        return out;
    }
    let returned = ctx.get(RETURN_KEY).and_then(Value::as_object).cloned().unwrap_or_default();
    let mut result: Fields = if share { ctx.iter().filter(|(k, _)| !NOT_SHARED_BACK.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect() } else { Fields::new() };
    result.extend(returned.iter().map(|(k, v)| (k.clone(), v.clone())));
    result.insert("returned".into(), Value::Object(returned));
    let mut out: Fields = [("ok".to_string(), json!(true)), ("result".to_string(), Value::Object(result)), ("substeps".to_string(), json!(steps))].into_iter().collect();
    if !ctx.contains_key(RETURN_KEY) && has_return {
        out.insert("stop".into(), json!(true)); // no Return reached: the caller's path ends here too
    }
    out
}

/// `_last_outputs`: what each node made in its latest run on this PC.
fn last_outputs(wf: &Value) -> Fields {
    let mut out = Fields::new();
    for run in wf["runs"].as_array().into_iter().flatten().rev() {
        for (nid, values) in run["node_outputs"].as_object().into_iter().flatten() {
            if values.is_object() && !out.contains_key(nid) {
                out.insert(nid.clone(), values.clone());
            }
        }
    }
    out
}

/// `_used_up`: what this node made last was kept ("Use this") after it was made.
fn used_up(wf: &Value, nid: &str) -> bool {
    for run in wf["runs"].as_array().into_iter().flatten().rev().filter(|r| r.is_object()) {
        if run["kept"].as_array().is_some_and(|k| k.iter().any(|v| v.as_str() == Some(nid))) {
            return true;
        }
        if run["steps"].as_array().into_iter().flatten().any(|s| s.get("id").and_then(Value::as_str) == Some(nid) && ok_of(s)) {
            return false;
        }
    }
    false
}

/// `_feeders`: every node wired into this one, all the way back.
fn feeders(flow: &Flow, nid: &str) -> HashSet<String> {
    let mut seen = HashSet::new();
    let mut todo = vec![nid.to_string()];
    while let Some(at) = todo.pop() {
        for (src, _) in flow.feeds.get(&at).into_iter().flat_map(|f| f.values()) {
            if seen.insert(src.clone()) {
                todo.push(src.clone());
            }
        }
    }
    seen
}

/// `run_node`: run one node now; what feeds it reuses what it made last run.
/// `kept_from`: "Use this", the nodes whose output this run takes and so uses up.
/// `run_chat`: the chat whose ducky asked for it ('' for the panel).
pub fn run_node(api: Arc<Api>, rt: Handle, workflow_id: &str, node_id: &str, person: bool, kept_from: &[String], run_chat: &str) -> Value {
    let mut run = Runner::new(api, rt, person);
    run.run_chat = run_chat.trim().to_string();
    let Some(wf) = run.workflow(workflow_id) else { return json!({"ok": false, "error": store::NOT_FOUND, "steps": []}) };
    let wid = text(wf.get("id"));
    let (nodes, edges) = graph_of(&wf);
    let Some(node) = nodes.get(node_id).cloned() else { return json!({"ok": false, "error": "That node isn't in the saved workflow; save first.", "steps": [], "id": wid}) };
    let mut flow = Flow::new(nodes.clone(), edges);
    flow.run_missing_steps = true;
    let nid = pystr(&node["id"]);
    let mut remake: HashSet<String> = if text(node.get("type")) == "util.preview" { flow.feeds.get(&nid).into_iter().flat_map(|f| f.values().map(|(s, _)| s.clone())).collect() } else { HashSet::new() };
    let made: Vec<String> = std::iter::once(nid.clone()).chain(remake.iter().cloned()).collect();
    for one in made {
        if used_up(&wf, &one) {
            remake.extend(feeders(&flow, &one));
        }
    }
    for (other, values) in last_outputs(&wf) {
        if other != nid && nodes.contains_key(&other) && !remake.contains(&other) {
            flow.outputs.insert(other, values);
        }
    }
    let mut ctx: Fields = Fields::new();
    ctx.insert("caller_conv_id".into(), json!(""));
    ctx.insert("files".into(), json!([]));
    ctx.insert("nodes".into(), Value::Object(flow.outputs.clone()));
    run.stack.push(wid.clone());
    run.workflow_names.push(text(wf.get("name")));
    let run_id = short_id();
    run.live = Some((wid.clone(), run_id.clone()));
    register_run(run.api.repos.data_dir(), &wid, &run_id, &run.cancel, Some(run.api.clone()), Some(run.terminals.clone()));
    let started = now();
    run.push(json!({"type": "workflow_run", "id": wid, "run": run_id, "state": "started", "conv": "", "name": text(wf.get("name")),
        "plan": [{"node": nid, "label": flow.name(&nid), "type": text(node.get("type"))}]}));
    let step = {
        let _terminal_scope = TerminalScopeGuard::enter(&run);
        if flow.is_step(&run, &nid) {
            run.live_step(&nid, "running", "", &flow.name(&nid), "");
            let step = match flow.resolve(&mut run, &node, &mut ctx) {
                Err(why) => failed_step(&nid, &text(node.get("type")), &flow.name(&nid), &why),
                Ok(inputs) => exec(&mut run, &node, &ctx, inputs),
            };
            flow.order.push(step.clone());
            flow.record(&run, &nid, &step, &mut ctx);
            run.live_step(&nid, if ok_of(&step) { "ok" } else { "error" }, "", "", &error_of(&step));
            step
        } else {
            flow.run_data(&mut run, &nid, &mut ctx)
        }
    };
    let ok = ok_of(&step);
    let error = if ok { String::new() } else { format!("{}: {}", flow.name(&nid), Some(error_of(&step)).filter(|e| !e.is_empty()).unwrap_or_else(|| "failed".into())) };
    unregister(&wid, &run_id);
    let mut end = json!({"type": "workflow_run", "id": wid, "run": run_id, "state": if run.cancelled() { "stopped" } else if ok { "done" } else { "error" }});
    if !error.is_empty() {
        end["error"] = json!(error);
    }
    run.push(end);
    let node_outputs = flow.summary(run.api.repos.data_dir());
    let steps = flow.order.clone();
    let mut record = json!({"run": run_id, "started": started, "ended": now(), "ok": ok, "error": error, "trigger_id": format!("node:{nid}"), "steps": steps, "node_outputs": node_outputs});
    if ok && !kept_from.is_empty() {
        record["kept"] = json!(kept_from);
    }
    run.append_run(&wid, record);
    let mut out = json!({"ok": ok, "error": error, "id": wid, "run": run_id, "steps": steps, "node_outputs": node_outputs});
    if !ok && needs_review(&steps) {
        out["needs_review"] = json!(true);
    }
    out
}

/// `keep_preview`: "Use this" on a picture: run the steps that take it with exactly the one
/// on screen (the last run's), not a new one.
pub fn keep_preview(api: Arc<Api>, rt: Handle, workflow_id: &str, node_id: &str) -> Value {
    let Some(wf) = Runner::new(api.clone(), rt.clone(), false).workflow(workflow_id) else { return json!({"ok": false, "error": store::NOT_FOUND, "steps": []}) };
    let wid = text(wf.get("id"));
    let (nodes, edges) = graph_of(&wf);
    let type_of = |id: &str| nodes.get(id).map(|n| text(n.get("type"))).unwrap_or_default();
    let data: Vec<&Value> = edges.iter().filter(|e| text(e.get("kind")) == DATA_KIND).collect();
    let sources: HashSet<String> = if type_of(node_id) == "util.preview" {
        data.iter().filter(|e| pystr(&e["target"]) == node_id).map(|e| pystr(&e["source"])).collect()
    } else {
        HashSet::from([node_id.to_string()])
    };
    let users: std::collections::BTreeSet<String> = data
        .iter()
        .filter(|e| sources.contains(&pystr(&e["source"])))
        .map(|e| pystr(&e["target"]))
        .filter(|t| t != node_id && type_of(t) != "util.preview")
        .collect();
    if sources.is_empty() || users.is_empty() {
        return json!({"ok": false, "error": "Nothing takes this picture yet: wire it into a step (like Save to card).", "steps": [], "id": wid});
    }
    let mut kept: Vec<String> = sources.into_iter().collect();
    kept.sort();
    let (mut steps, mut node_outputs) = (Vec::new(), json!({}));
    for target in users {
        let step = run_node(api.clone(), rt.clone(), workflow_id, &target, false, &kept, "");
        steps.extend(step["steps"].as_array().cloned().unwrap_or_default());
        if step.get("node_outputs").is_some_and(truthy) {
            node_outputs = step["node_outputs"].clone();
        }
        if !truthy(&step["ok"]) {
            let error = Some(text(step.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "failed".into());
            return json!({"ok": false, "error": error, "id": wid, "node_outputs": node_outputs, "steps": steps});
        }
    }
    json!({"ok": true, "error": "", "id": wid, "node_outputs": node_outputs, "steps": steps})
}

/// `last_inputs`: the input values this node ran with in its latest recorded run here.
pub fn last_inputs(wf: &Value, node_id: &str) -> Fields {
    let runs = wf["runs"].as_array().map(Vec::as_slice).unwrap_or_default();
    runs.iter()
        .rev()
        .flat_map(|run| run["steps"].as_array().map(Vec::as_slice).unwrap_or_default().iter().rev())
        .find(|step| step["id"] == node_id && step["inputs"].is_object())
        .and_then(|step| step["inputs"].as_object().cloned())
        .unwrap_or_default()
}

/// What Test runs: one Custom code node's draft (`code`, else its saved code).
pub struct DraftRun {
    pub code: Option<String>,
    pub inputs: Option<Fields>,
    pub settings: Option<Value>,
    pub dry_run: bool,
    pub person: bool,
    /// The chat whose ducky asked for it ('' for the panel).
    pub run_chat: String,
}

/// `run_code_draft`: run one Custom code node now, without saving it or logging a run.
/// `{ok, outputs, log, tool_calls, error: {message, line, col} | null, ms}`.
pub fn run_code_draft(api: Arc<Api>, rt: Handle, workflow_id: &str, node_id: &str, draft: DraftRun) -> Value {
    let started = Instant::now();
    let failed = |message: &str| json!({"ok": false, "outputs": {}, "log": "", "tool_calls": [], "error": {"message": message, "line": null, "col": null}, "ms": started.elapsed().as_millis() as u64});
    let mut run = Runner::new(api, rt, draft.person);
    run.run_chat = draft.run_chat.trim().to_string();
    let Some(wf) = run.workflow(workflow_id) else { return failed(store::NOT_FOUND) };
    let (nodes, _) = graph_of(&wf);
    let Some(mut node) = nodes.get(node_id).cloned() else { return failed("That node isn't in the saved workflow; save first.") };
    if text(node.get("type")) != store::CODE_TYPE {
        let Some(code) = draft.code.as_ref() else { return failed("This node has no custom code yet.") };
        let cfg = node["config"].clone();
        let inputs = if truthy(&cfg["inputs"]) { cfg["inputs"].clone() } else { json!({}) };
        node["type"] = json!(store::CODE_TYPE);
        node["config"] = json!({"code": code, "inputs": inputs, "settings": {}, "spend": cfg["spend"] == true});
    }
    let wid = text(wf.get("id"));
    let nid = text(node.get("id"));
    let mut ctx = Fields::new();
    ctx.insert("caller_conv_id".into(), json!(""));
    ctx.insert("workflow_name".into(), json!(text(wf.get("name"))));
    ctx.insert("nodes".into(), Value::Object(last_outputs(&wf)));
    ctx.insert("files".into(), json!([]));
    let inputs = draft.inputs.clone().unwrap_or_else(|| last_inputs(&wf, &nid));
    run.stack.push(wid.clone());
    run.workflow_names.push(text(wf.get("name")));
    let run_id = short_id();
    register_run(run.api.repos.data_dir(), &wid, &run_id, &run.cancel, Some(run.api.clone()), Some(run.terminals.clone()));
    let (step, calls) = {
        let _terminal_scope = TerminalScopeGuard::enter(&run);
        code::step_with(&mut run, &node, &ctx, &inputs, &code::Draft { code: draft.code, settings: draft.settings, dry_run: draft.dry_run })
    };
    let ok = step.get("ok") == Some(&Value::Bool(true));
    end_quiet_run(run.api.repos.data_dir(), &wid, &run_id, if run.cancel.load(Ordering::SeqCst) { "stopped" } else if ok { "done" } else { "error" });
    let error = if ok {
        Value::Null
    } else {
        let at = step.get("code_error").cloned().unwrap_or(json!({}));
        let message = [at.get("message"), step.get("error")].into_iter().flatten().find(|m| truthy(m)).map(pystr).unwrap_or_else(|| "failed".into());
        json!({"message": message, "line": at.get("line"), "col": at.get("col")})
    };
    let mut out = json!({"ok": ok, "outputs": step.get("outputs").cloned().unwrap_or(json!({})), "log": text(step.get("log")), "tool_calls": calls, "error": error, "ms": started.elapsed().as_millis() as u64});
    if step.get("needs_review").is_some_and(truthy) {
        out["needs_review"] = json!(true);
    }
    out
}

/// `emit_trigger`: run every enabled workflow here whose trigger node matches (a shared
/// one only where "Run on this PC" is on).
/// `run_chat`: the chat whose ducky fired it ('' for the panel); each run it starts runs for
/// that chat, as Python's outermost run takes the calling chat.
pub fn emit_trigger(api: Arc<Api>, rt: Handle, trigger_id: &str, payload: Fields, run_chat: &str) -> Value {
    let tid = trigger_id.trim().to_string();
    if tid.is_empty() {
        return json!({"ok": false, "error": "trigger_id required", "runs": []});
    }
    let payload: Fields = payload.into_iter().filter(|(k, _)| !PERSON_KEYS.contains(&k.as_str())).collect();
    let every = rt.block_on(store::all_workflows(&api)).unwrap_or_default();
    let mut runs = Vec::new();
    for wf in every.iter().filter(|wf| wf.get("enabled").is_some_and(truthy) && super::scheduler::runs_here(wf)) {
        let wid = text(wf.get("id"));
        let Some(full) = rt.block_on(store::runnable(&api, &wid)) else { continue };
        if full["graph"]["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object()).any(|n| matches_trigger(n, &tid, &payload)) {
            runs.push(run_workflow(api.clone(), rt.clone(), &wid, Start { trigger_id: tid.clone(), payload: payload.clone(), run_chat: run_chat.to_string(), ..Default::default() }));
        }
    }
    json!({"ok": true, "trigger_id": tid, "runs": runs})
}

// --------------------------------------------------------------------------- panel calls

pub(super) fn blocking<F: FnOnce(Handle) -> Value + Send + 'static>(work: F) -> impl std::future::Future<Output = Result<Value, String>> {
    let rt = Handle::current();
    async move { tokio::task::spawn_blocking(move || work(rt)).await.map_err(|why| format!("workflow run failed: {why}")) }
}

pub async fn run_workflow_call(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let wid = text(args.get("workflow_id"));
    let mut payload = args.get("payload").and_then(Value::as_object).cloned().unwrap_or_default();
    payload.insert("_person_started".into(), json!(true)); // Test in the editor: a person started it
    let start = Start {
        trigger_id: text(args.get("trigger_id")),
        payload,
        starter_id: text(args.get("starter_id")),
        prompt: text(args.get("prompt")),
        files: args.get("files").filter(|f| !f.is_null()).cloned(),
        caller_conv_id: text(args.get("caller_conv_id")),
        run_id: String::new(),
        run_chat: String::new(), // the panel: a person, no chat
    };
    blocking(move |rt| run_workflow(api, rt, &wid, start)).await
}

pub async fn run_workflow_node(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (wid, nid) = (text(args.get("workflow_id")), text(args.get("node_id")));
    blocking(move |rt| run_node(api, rt, &wid, &nid, true, &[], "")).await
}

/// `keep_workflow_preview`: "Use this" on a node's picture.
pub async fn keep_workflow_preview(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (wid, nid) = (text(args.get("workflow_id")), text(args.get("node_id")));
    blocking(move |rt| keep_preview(api, rt, &wid, &nid)).await
}

/// `test_workflow_node`: the Code tab's Test (a person pressed it), nothing saved.
pub async fn test_workflow_node(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (wid, nid) = (text(args.get("workflow_id")), text(args.get("node_id")));
    let draft = DraftRun {
        code: args.get("code").and_then(Value::as_str).map(str::to_string),
        inputs: args.get("inputs").and_then(Value::as_object).cloned(),
        settings: args.get("settings").filter(|s| s.is_object()).cloned(),
        dry_run: args.get("dry_run").is_some_and(truthy),
        person: true,
        run_chat: String::new(),
    };
    blocking(move |rt| run_code_draft(api, rt, &wid, &nid, draft)).await
}

pub async fn stop_workflow(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let data_dir = api.repos.data_dir().to_path_buf();
    let (wid, rid) = (text(args.get("workflow_id")), text(args.get("run_id")));
    let stopped = tokio::task::spawn_blocking(move || stop(&data_dir, &wid, &rid)).await.unwrap_or(false);
    Ok(json!({"ok": true, "stopped": stopped}))
}

/// The live events of every run of the last day, from any process, and the hidden cards.
pub async fn workflow_run_snapshot(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let data_dir = api.repos.data_dir().to_path_buf();
    tokio::task::spawn_blocking(move || json!({"ok": true, "events": live_runs::snapshot(&data_dir), "dismissed": live_runs::dismissed(&data_dir)})).await.map_err(|e| e.to_string())
}

pub async fn dismiss_workflow_run(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let data_dir = api.repos.data_dir().to_path_buf();
    let (chat, rid) = (text(args.get("chat_id")), text(args.get("run_id")));
    let done = tokio::task::spawn_blocking(move || live_runs::dismiss(&data_dir, &chat, &rid)).await.map_err(|e| e.to_string())?;
    Ok(match done {
        Ok(()) => json!({"ok": true}),
        Err(why) => json!({"ok": false, "error": why}),
    })
}

pub async fn emit_workflow_trigger(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let tid = text(args.get("trigger_id"));
    let payload = args.get("payload").and_then(Value::as_object).cloned().unwrap_or_default();
    blocking(move |rt| emit_trigger(api, rt, &tid, payload, "")).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wires_of_a_kind_else_main() {
        let edges = vec![json!({"source": "a", "target": "b"}), json!({"source": "a", "target": "c", "kind": "true"}), json!({"source": "a", "target": "d", "kind": "data"})];
        assert_eq!(next_ids(&edges, "a", "true"), vec!["c"]);
        assert_eq!(next_ids(&edges, "a", "false"), vec!["b"]);
        assert!(next_ids(&edges, "a", "done").is_empty());
        assert_eq!(next_ids(&edges, "a", "main"), vec!["b"]);
    }

    #[test]
    fn triggers_match_on_shared_values() {
        let node = json!({"type": "discord.message", "config": {"roles": ["a", "b"], "channel": "x"}});
        let payload = |v: Value| v.as_object().unwrap().clone();
        assert!(matches_trigger(&node, "discord.message", &payload(json!({"roles": ["b"], "channel": "x"}))));
        assert!(!matches_trigger(&node, "discord.message", &payload(json!({"roles": ["c"], "channel": "x"}))));
        assert!(!matches_trigger(&node, "discord.message", &payload(json!({"channel": "x"}))));
        assert!(matches_trigger(&node, "discord.message", &Fields::new()));
    }

    #[test]
    fn repeat_caps_its_tries() {
        let cfg = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(repeat_tries(&cfg(json!({}))), Ok(3));
        assert_eq!(repeat_tries(&cfg(json!({"max": "50"}))), Ok(10));
        assert_eq!(repeat_tries(&cfg(json!({"max": 0}))), Ok(1));
        assert!(repeat_tries(&cfg(json!({"max": "x"}))).is_err());
    }

    /// A built-in step with no answer here once failed every run with "This backend doesn't
    /// answer this yet" (the UEFN window steps), or passed its input on as if it ran.
    #[test]
    fn every_built_in_action_step_has_an_answer() {
        // What `exec_node` runs itself; every other built-in is `steps::run_step`'s.
        let own = ["code.js", "flow.wait", "flow.foreach", "flow.repeat", "workflow.call"];
        let actions: Vec<String> = super::super::catalog::BUILTIN.iter().filter(|n| n["role"] == "action").map(|n| text(n.get("type"))).collect();
        assert!(actions.len() > 40, "builtin_nodes.json lost its steps: {actions:?}");
        let missing: Vec<&String> = actions.iter().filter(|t| !own.contains(&t.as_str()) && !steps::answers(t)).collect();
        assert!(missing.is_empty(), "no answer in the runner for {missing:?}");
        for ntype in ACTION_TYPES {
            assert!(own.contains(&ntype) || END_TYPES.contains(&ntype) || steps::answers(ntype), "{ntype}");
        }
    }

    #[test]
    fn stop_reaches_registered_runs() {
        let flag = Arc::new(AtomicBool::new(false));
        let dir = std::env::temp_dir().join(format!("wf-stop-{}", uuid4()));
        register_run(&dir, "wf-stop-test", "r1", &flag, None, None);
        assert!(stop_here("wf-stop-test", ""));
        assert!(flag.load(Ordering::SeqCst));
        unregister("wf-stop-test", "r1");
        assert!(!stop_here("wf-stop-test", ""));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_quiet_run_ends_in_its_live_file() {
        let dir = std::env::temp_dir().join(format!("wf-quiet-{}", uuid4()));
        register_run(&dir, "wf-quiet", "r1", &Arc::new(AtomicBool::new(false)), None, None);
        assert!(live_runs::running(&dir, "wf-quiet"), "our own process: the file counts as running");
        end_quiet_run(&dir, "wf-quiet", "r1", "done");
        assert!(!live_runs::running(&dir, "wf-quiet"), "a Test must not hold the update switch");
        assert!(!stop_here("wf-quiet", ""));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn workflow_terminal_scopes_hold_close_nest_and_cancel() {
        use crate::terminals::manager::MANAGER;
        let make_run = |api: Arc<Api>| Runner {
            api,
            rt: Handle::current(),
            cancel: Arc::new(AtomicBool::new(false)),
            specs: Fields::new(),
            starters: HashSet::new(),
            stack: Vec::new(),
            workflow_names: Vec::new(),
            live: None,
            output_parents: Vec::new(),
            person: true,
            seats: Fields::new(),
            run_chat: String::new(),
            typed_args: Fields::new(),
            terminals: Arc::new(Mutex::new(Vec::new())),
        };
        let dir = std::env::temp_dir().join(format!("wf-term-scope-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();

        // 1) Normal scope exit releases hold and closes tracked terminal (as opened by tool.call / code.js).
        let run = make_run(api.clone());
        let opened = MANAGER.spawn(&api, "bash", &cwd, "wf-normal", false, "", false, false, true, &[]).await;
        let sid_normal = opened["session_id"].as_str().unwrap().to_string();
        let tool_out: Fields = serde_json::from_value(json!({"ok": true, "result": {"data": {"ok": true, "session_id": sid_normal}}})).unwrap();
        {
            let _scope = TerminalScopeGuard::enter(&run);
            track_opened_terminal(&run.terminals, "ducky_terminal_open", &tool_out);
            assert!(MANAGER.is_held(&sid_normal));
            assert!(MANAGER.get(&sid_normal).is_some());
        }
        assert!(!MANAGER.is_held(&sid_normal));
        assert!(MANAGER.get(&sid_normal).is_none());

        // 2) Nested sub-workflow scope: inner terminal closes when inner exits, outer stays held
        //    (even if inner re-tracks the outer terminal ID), and outer closes when outer exits.
        let outer = MANAGER.spawn(&api, "bash", &cwd, "wf-outer", false, "", false, false, true, &[]).await;
        let inner = MANAGER.spawn(&api, "bash", &cwd, "wf-inner", false, "", false, false, true, &[]).await;
        let sid_outer = outer["session_id"].as_str().unwrap().to_string();
        let sid_inner = inner["session_id"].as_str().unwrap().to_string();
        {
            let _outer_scope = TerminalScopeGuard::enter(&run);
            track_terminal_in(&run.terminals, &sid_outer);
            {
                let _inner_scope = TerminalScopeGuard::enter(&run);
                track_terminal_in(&run.terminals, &sid_outer); // reused from outer: must stay owned by outer
                track_terminal_in(&run.terminals, &sid_inner);
                assert!(MANAGER.is_held(&sid_outer) && MANAGER.is_held(&sid_inner));
            }
            // Inner closed, outer still open and held.
            assert!(MANAGER.get(&sid_inner).is_none());
            assert!(MANAGER.get(&sid_outer).is_some() && MANAGER.is_held(&sid_outer));
        }
        assert!(MANAGER.get(&sid_outer).is_none() && !MANAGER.is_held(&sid_outer));

        // 3) Panic inside scope still drops guard and closes terminal.
        let panic_term = MANAGER.spawn(&api, "bash", &cwd, "wf-panic", false, "", false, false, true, &[]).await;
        let sid_panic = panic_term["session_id"].as_str().unwrap().to_string();
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _scope = TerminalScopeGuard::enter(&run);
            track_terminal_in(&run.terminals, &sid_panic);
            assert!(MANAGER.is_held(&sid_panic));
            panic!("boom");
        }));
        assert!(panic_res.is_err());
        assert!(MANAGER.get(&sid_panic).is_none() && !MANAGER.is_held(&sid_panic));

        // 4) Normal exit preserves a terminal waiting on an Allow card (releasing only the hold),
        //    whereas Stop (`stop_here`) force-closes it immediately.
        let card_term = MANAGER.spawn(&api, "bash", &cwd, "wf-card", false, "", false, false, true, &[]).await;
        let sid_card = card_term["session_id"].as_str().unwrap().to_string();
        let pending = MANAGER.request(&api, &sid_card, "echo hi", "ducky_terminal_run", "", false, true, true, 30.0).unwrap();
        {
            let _scope = TerminalScopeGuard::enter(&run);
            track_terminal_in(&run.terminals, &sid_card);
        }
        assert!(!MANAGER.is_held(&sid_card));
        assert!(MANAGER.get(&sid_card).is_some(), "Allow card must keep terminal on normal exit");
        let _ = MANAGER.reject(&api, &pending.request_id, "test cleanup");
        let _ = MANAGER.kill(&api, &sid_card, false);

        // 5) Stop (`stop_here`) immediately kills held terminals even if an Allow card is pending.
        let cancel_run = make_run(api.clone());
        let stop_term = MANAGER.spawn(&api, "bash", &cwd, "wf-stop", false, "", false, false, true, &[]).await;
        let sid_stop = stop_term["session_id"].as_str().unwrap().to_string();
        let _ = MANAGER.request(&api, &sid_stop, "echo hi", "ducky_terminal_run", "", false, true, true, 30.0).unwrap();
        let _scope = TerminalScopeGuard::enter(&cancel_run);
        track_terminal_in(&cancel_run.terminals, &sid_stop);
        register_run(&dir, "wf-cancel-term", "r-stop", &cancel_run.cancel, Some(api.clone()), Some(cancel_run.terminals.clone()));
        assert!(stop_here("wf-cancel-term", "r-stop"));
        assert!(MANAGER.get(&sid_stop).is_none(), "Stop must force-kill held workflow terminals immediately");
        unregister("wf-cancel-term", "r-stop");
        let _ = std::fs::remove_dir_all(dir);
    }
}
