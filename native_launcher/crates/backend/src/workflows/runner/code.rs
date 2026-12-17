//! The Custom code step (`automations/code_node.py`'s `run_step` and `_Host`).
//!
//! Pins, problems and settings come from [`crate::workflows::code_check::declared`] for
//! the code as it is now, so an edit runs without a save first. `ducky.tool` calls go through
//! [`super::super::services::tool`]; `ducky.builtin` runs the nodes of `nodes` and the
//! file, mesh, image, document and model steps.

use std::sync::Arc;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{Fields, Runner, STOPPED};
use crate::api::Api;
use crate::workflows::expr::evaluate;
use crate::workflows::graph::text;
use crate::workflows::js::{self, Host, Settings, MEMORY_MB};
use crate::workflows::nodes::{self, expression_scope, node_pins, template};
use crate::workflows::store;

pub const REVIEW: &str = "Review this code before it runs: it was changed by an agent. Open the node and press Review, or run it once yourself.";
const SPEND_KEYS: [&str; 2] = ["spend", "confirm_spend"];
const FLOW_TYPES: [&str; 17] = [
    "start.manual", "start.cron", "start.chat", "spotlight.step", "spotlight.closed", "flow.input", "flow.output", "flow.end", "flow.foreach", "flow.repeat", "flow.branch", "logic.if",
    "workflow.call", "fortnite.servers", "pipeline.finish", "util.preview", "code.js",
];
const NOT_BUILTIN_TOOL: &str = "tool.call can't run through ducky.builtin: call tools with ducky.tool and list each one in node.tools.";

pub fn code_sha(code: &str) -> String {
    format!("{:x}", Sha256::digest(code.as_bytes()))
}

fn fail(why: impl Into<String>) -> Fields {
    [("ok".to_string(), json!(false)), ("error".to_string(), json!(why.into())), ("result".to_string(), json!({}))].into_iter().collect()
}

fn names(raw: Option<&Value>) -> Vec<String> {
    raw.and_then(Value::as_array).into_iter().flatten().map(|v| text(Some(v))).collect()
}

/// `_settings`: each setting's default, then what is set on the node.
fn settings(spec: Option<&Value>, values: Option<&Value>) -> Value {
    let mut out: Fields = spec.and_then(Value::as_array).into_iter().flatten().filter(|f| f.get("id").is_some_and(crate::store::pyjson::truthy)).filter_map(|f| Some((text(f.get("id")), f.get("default")?.clone()))).collect();
    out.extend(values.and_then(Value::as_object).cloned().unwrap_or_default());
    Value::Object(out)
}

/// The Rust side of one code step's `ducky` calls.
struct CodeHost {
    api: Arc<Api>,
    rt: tokio::runtime::Handle,
    /// Test with dry run: tool calls are recorded, not made.
    dry_run: bool,
    calls: Arc<std::sync::Mutex<Vec<Value>>>,
    folder: std::path::PathBuf,
    nid: String,
    spend: bool,
    ctx: Fields,
    tools: Vec<String>,
    builtins: Vec<String>,
    specs: Fields,
    targets: Vec<(String, String, String)>,
    counter: usize,
    run_chat: String,
    workflow_name: String,
    terminals: super::TerminalStack,
    /// `_typed`: the plain string literals of this approved Local code; a
    /// `ducky_terminal_run` command that is one of them runs without the card.
    literals: std::collections::HashSet<String>,
}

impl CodeHost {
    fn builtin(&mut self, args: &[Value]) -> Result<Value, String> {
        let ntype = text(args.first()).trim().to_string();
        if FLOW_TYPES.contains(&ntype.as_str()) {
            return Err(format!("{ntype} steers the run, so code can't run it."));
        }
        if ntype == "tool.call" {
            return Err(NOT_BUILTIN_TOOL.into());
        }
        if !self.builtins.contains(&ntype) {
            return Err(format!("{} isn't in node.builtins: add it there to run it.", if ntype.is_empty() { "That node" } else { &ntype }));
        }
        let pick = |at: usize| match args.get(at) {
            None | Some(Value::Null) => Some(Fields::new()),
            Some(Value::Object(o)) => Some(o.clone()),
            Some(_) => None,
        };
        let (Some(values), Some(config)) = (pick(1), pick(2)) else { return Err(format!("{ntype}: input and config must be objects.")) };
        let mut config: Fields = config.into_iter().filter(|(k, _)| !SPEND_KEYS.contains(&k.as_str())).collect();
        if self.spend {
            config.insert("spend".into(), json!(true));
        }
        self.record(json!({"name": ntype, "args": {"input": values, "config": config}, "dry_run": self.dry_run, "builtin": true}));
        if self.dry_run {
            return Ok(json!({"ok": true, "dry_run": true}));
        }
        let Some(spec) = self.specs.get(&ntype).cloned() else { return Err(format!("There is no {ntype} node on this PC.")) };
        self.counter += 1;
        let label = Some(text(spec.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| ntype.clone());
        let data_dir = self.api.repos.data_dir().to_path_buf();
        let found = nodes::run(&ntype, &config, &values, &self.ctx).or_else(|| super::steps::folder_op(&self.api, &self.rt, &ntype, &config, &values, &self.folder, &data_dir));
        let step = match found {
            None => return Err(format!("{label} can't run through ducky.builtin ({ntype}).")),
            Some(Err(why)) => return Err(format!("{label}: {why}")),
            Some(Ok(step)) => step,
        };
        if step.get("ok") == Some(&Value::Bool(false)) {
            return Err(format!("{label}: {}", Some(text(step.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "failed".into())));
        }
        // `_outputs_of`: its outputs, else its result (cut to its output pins when it has them).
        if let Some(Value::Object(outs)) = step.get("outputs") {
            return Ok(Value::Object(outs.clone()));
        }
        let result = step.get("result").and_then(Value::as_object).cloned().unwrap_or_default();
        let synthetic = json!({"id": format!("{}-{}", self.nid, self.counter), "type": ntype, "config": config});
        let pins = node_pins(&synthetic, Some(&spec), &mut |_| None)["outputs"].as_array().cloned().unwrap_or_default();
        if pins.is_empty() {
            return Ok(Value::Object(result));
        }
        Ok(Value::Object(pins.iter().map(|p| text(p.get("id"))).map(|id| (id.clone(), result.get(&id).cloned().unwrap_or(Value::Null))).collect()))
    }

    /// `_record`: the first 200 calls, for Test's list.
    fn record(&self, entry: Value) {
        if let Ok(mut calls) = self.calls.lock() {
            if calls.len() < 200 {
                calls.push(entry);
            }
        }
    }

    fn scope(&self, raw: Option<&Value>, what: &str) -> Result<Option<Fields>, String> {
        match raw {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(o)) => Ok(Some(o.clone())),
            Some(_) => Err(format!("{what}: scope must be an object.")),
        }
    }
}

impl Host for CodeHost {
    fn call(&mut self, name: &str, args: Vec<Value>) -> Result<Value, String> {
        match name {
            "tool" => {
                let tool = text(args.first()).trim().to_string();
                if !self.tools.contains(&tool) {
                    return Err(format!("{} isn't in node.tools: add it there to call it.", if tool.is_empty() { "That tool" } else { &tool }));
                }
                let args = match args.get(1) {
                    None | Some(Value::Null) => Fields::new(),
                    Some(Value::Object(o)) => o.clone(),
                    Some(_) => return Err(format!("{tool}: arguments must be an object.")),
                };
                let args: Fields = args.into_iter().filter(|(k, _)| !SPEND_KEYS.contains(&k.as_str())).collect();
                self.record(json!({"name": tool, "args": args, "dry_run": self.dry_run}));
                if self.dry_run {
                    return Ok(json!({"ok": true, "dry_run": true}));
                }
                let typed = match args.get("command").and_then(Value::as_str) {
                    Some(command) if tool == "ducky_terminal_run" && !command.trim().is_empty() && self.literals.contains(command) => command.to_string(),
                    _ => String::new(),
                };
                let grant = crate::workflows::grants::Grant { typed_command: typed, run_chat: self.run_chat.clone(), workflow_name: self.workflow_name.clone() };
                let called = super::steps::invoke_tool_shown(&self.rt, &self.api, &self.targets, &tool, Value::Object(args), grant);
                super::track_opened_terminal(&self.terminals, &tool, &called);
                if called.get("ok") != Some(&Value::Bool(true)) {
                    return Err(Some(text(called.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| format!("{tool} failed")));
                }
                let out = called.get("result").cloned().unwrap_or_else(|| json!({}));
                Ok(out.get("data").or(out.get("output")).cloned().unwrap_or(Value::Null))
            }
            "builtin" => self.builtin(&args),
            "expr" => {
                let scope = self.scope(args.get(1), "expr")?.unwrap_or_default();
                evaluate(&text(args.first()), &expression_scope(&scope, &self.ctx))
            }
            "template" => {
                let mut scope = self.ctx.clone();
                scope.extend(self.scope(args.get(1), "template")?.unwrap_or_default());
                Ok(template(args.first().unwrap_or(&Value::Null), &scope))
            }
            other => Err(format!("ducky.{other} isn't there.")),
        }
    }

    fn log(&mut self, output: &str) {
        let events = self.targets.iter().map(|(wid, run, node)| json!({"type": "workflow_output", "id": wid, "run": run, "node": node, "source": "log", "session_id": "", "output": output})).collect();
        self.api.publish(events);
    }
}

/// `_calling_chat_allows_everything`: the chat that started the run said "Allow everything".
fn chat_allows_everything(run: &Runner) -> bool {
    use crate::tools::panel::permission::{allows_everything, Kv};
    if run.run_chat.is_empty() {
        return false;
    }
    let rows = run.block_on(Kv::open());
    allows_everything(&rows, &run.run_chat)
}

/// What Test runs instead of the saved node (`run_code_draft`).
#[derive(Default)]
pub struct Draft {
    pub code: Option<String>,
    pub settings: Option<Value>,
    pub dry_run: bool,
}

/// `run_step` for the saved code of a `code.js` node.
pub fn step(run: &mut Runner, node: &Value, ctx: &Fields, inputs: &Fields) -> Fields {
    step_with(run, node, ctx, inputs, &Draft::default()).0
}

/// `run_step`: the saved code, or the draft's; also the `ducky.tool` calls it made (or, dry, would make).
pub fn step_with(run: &mut Runner, node: &Value, ctx: &Fields, inputs: &Fields, draft: &Draft) -> (Fields, Vec<Value>) {
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let step = run_code(run, node, ctx, inputs, draft, &calls);
    let made = calls.lock().map(|c| c.clone()).unwrap_or_default();
    (step, made)
}

fn run_code(run: &mut Runner, node: &Value, ctx: &Fields, inputs: &Fields, draft: &Draft, calls: &Arc<std::sync::Mutex<Vec<Value>>>) -> Fields {
    let cfg = node.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
    let Some(wf) = run.stack.last().and_then(|wid| run.workflow(wid)) else { return fail("Custom code runs inside a saved workflow.") };
    let wid = text(wf.get("id"));
    let nid = text(node.get("id"));
    let code = draft.code.clone().unwrap_or_else(|| text(cfg.get("code")));
    let code = if code.trim().is_empty() { crate::workflows::code_check::BLANK_CODE.to_string() } else { code };
    let sha = code_sha(&code);
    // `code_node.declared`: what the save wrote when it is this code, else checked now.
    let decl = crate::workflows::code_check::declared(&cfg, &code);
    let pins = decl["pins"].clone();
    let problem = decl.get("problems").and_then(Value::as_array).into_iter().flatten().find(|p| p.is_object() && Some(text(p.get("severity"))).filter(|s| !s.is_empty()).unwrap_or_else(|| "error".into()) == "error");
    if let Some(problem) = problem {
        let line = problem.get("line").cloned().unwrap_or(Value::Null);
        let message = text(problem.get("message"));
        let where_ = if crate::store::pyjson::truthy(&line) { format!("Line {}: ", nodes::py_text(&line)) } else { String::new() };
        let mut out = fail(format!("Fix the code first: {where_}{}", Some(message.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| "error".into())));
        out.insert("code_error".into(), json!({"line": line, "col": problem.get("col"), "message": message}));
        return out;
    }
    // `code_approval.gate`: Local only; a person's run approves this code, else it must be approved.
    if Some(text(wf["owner"].get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| store::LOCAL.into()) != store::LOCAL {
        return fail("Custom code runs in Local workflows for now.");
    }
    if draft.dry_run {
        // A dry run makes no call outside, so it needs no approval.
    } else if run.person {
        let _ = run.block_on(store::approve_code(&run.api, &wid, &nid, &sha, "person"));
    } else if !run.block_on(store::code_approved(&run.api, &wid, &nid, &sha)) {
        if !chat_allows_everything(run) {
            let mut out = fail(REVIEW);
            out.insert("needs_review".into(), json!(true));
            return out;
        }
        let _ = run.block_on(store::approve_code(&run.api, &wid, &nid, &sha, "chat"));
    }
    let literals = if run.block_on(store::code_approved(&run.api, &wid, &nid, &sha)) { crate::workflows::grants::literal_strings(&code) } else { Default::default() };
    let uses = decl["uses"].clone();
    let host = CodeHost {
        api: run.api.clone(),
        rt: run.rt.clone(),
        dry_run: draft.dry_run,
        calls: calls.clone(),
        folder: super::steps::node_folder(run, &nid),
        nid: nid.clone(),
        spend: cfg.get("spend") == Some(&Value::Bool(true)),
        ctx: ctx.clone(),
        tools: names(uses.get("tools")),
        builtins: names(uses.get("builtins")),
        specs: run.specs.clone(),
        targets: run.log_targets(&nid),
        counter: 0,
        run_chat: run.run_chat.clone(),
        workflow_name: run.current_workflow_name(),
        terminals: run.terminals.clone(),
        literals,
    };
    let setup = Settings {
        input: Value::Object(inputs.clone()),
        settings: settings(decl.get("settings_spec"), draft.settings.as_ref().or(cfg.get("settings"))),
        nodes: ctx.get("nodes").filter(|n| n.is_object()).cloned().unwrap_or_else(|| json!({})),
        run_info: json!({"workflow_id": wid, "workflow_name": text(wf.get("name")), "run_id": run.live.as_ref().map(|l| l.1.clone()).unwrap_or_default(), "caller_conv_id": text(ctx.get("caller_conv_id"))}),
        memory_mb: MEMORY_MB,
        // The node's own limit when it set one (1 s to 1 h), else js::TIME_LIMIT_S.
        timeout_s: cfg.get("timeout_sec").and_then(Value::as_u64).map_or(0, |s| s.clamp(1, 3600)),
    };
    let out = js::run(&code, setup, Box::new(host), run.cancel.clone());
    let mut step: Fields = [("ok".to_string(), json!(out["ok"] == Value::Bool(true))), ("result".to_string(), json!({})), ("log".to_string(), json!(text(out.get("log"))))].into_iter().collect();
    if out["ok"] == Value::Bool(true) {
        let value = out.get("value").and_then(Value::as_object).cloned().unwrap_or_default();
        let declared = json!({"type": "code.js", "config": {"pins": pins}});
        let outs = node_pins(&declared, None, &mut |_| None)["outputs"].as_array().cloned().unwrap_or_default();
        step.insert("outputs".into(), Value::Object(outs.iter().map(|p| text(p.get("id"))).map(|id| (id.clone(), value.get(&id).cloned().unwrap_or(Value::Null))).collect()));
        return step;
    }
    if out.get("stopped").is_some_and(crate::store::pyjson::truthy) {
        step.insert("stopped".into(), json!(true));
        step.insert("error".into(), json!(STOPPED));
        return step;
    }
    let error = out.get("error").cloned().unwrap_or(Value::Null);
    let message = Some(text(error.get("message"))).filter(|m| !m.is_empty()).unwrap_or_else(|| "failed".into());
    let line = error.get("line").cloned().unwrap_or(Value::Null);
    if crate::store::pyjson::truthy(&line) {
        step.insert("error".into(), json!(format!("Line {}: {message}", nodes::py_text(&line))));
        step.insert("code_error".into(), json!({"line": line, "col": error.get("col"), "message": message}));
    } else {
        step.insert("error".into(), json!(message));
    }
    step
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_is_hex_of_utf8() {
        assert_eq!(code_sha(""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn settings_take_defaults_then_values() {
        let out = settings(Some(&json!([{"id": "a", "default": 1}, {"id": "b"}, {"id": "c", "default": "x"}])), Some(&json!({"c": "y"})));
        assert_eq!(out, json!({"a": 1, "c": "y"}));
    }
}
