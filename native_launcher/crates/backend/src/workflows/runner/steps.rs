//! The step types that use the rest of the backend (`runner.py`'s `_exec_node` branches
//! past the pure nodes): files and models, tools, the Fortnite status page, chats and
//! agents, UEFN and play tests, the desktop spotlight and plugin steps.
//!
//! Every outside service goes through [`services`]; a service whose seat hasn't answered
//! yet fails the step with its name (`services::NOT_HERE`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::runtime::Handle;

use super::super::expr::{as_number, as_text, Num};
use super::super::graph::text;
use super::super::nodes::files::{file_ref, kind_of, path_of, run_folder, with_url};
use super::super::nodes::{glb, images, models, pdf, py_text, template};
use super::super::services;
use super::{Fields, Runner, STOPPED};
use crate::api::Api;
use crate::store::pyjson::truthy;

const AGENT_WAIT_CAP_S: f64 = 3600.0;
const PLAYER_WAIT_CAP_S: f64 = 120.0;
const LOG_WAIT_CAP_S: f64 = 120.0;
const CHOOSE_WAIT_CAP_MIN: f64 = 1440.0;
const SERVERS_WAIT_CAP_MIN: f64 = 240.0;
const STATUS_URL: &str = "https://status.epicgames.com/api/v2/summary.json";
const NEEDED: [&str; 3] = ["Login", "Game Services", "Matchmaking"];
const DOWN: [&str; 3] = ["major_outage", "partial_outage", "under_maintenance"];
const LIVE_MAINTENANCE: [&str; 2] = ["in_progress", "verifying"];
const CHOICES: [(&str, &str); 3] = [("use", "Use this"), ("retry", "Try again"), ("stop", "Stop")];
const YES: [&str; 5] = ["yes", "true", "approve", "ok", "pass"];
const NO: [&str; 4] = ["no", "false", "reject", "fail"];
const IMAGE_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];
pub const REPORTS_CHAT: &str = "Workflow reports";
const UEFN_TYPES: [&str; 6] = ["uefn.open_project", "uefn.launch", "uefn.close", "uefn.restart", "uefn.wait_ready", "uefn.wait_window"];
const PLAY_TYPES: [&str; 5] = ["uefn.check", "uefn.game.start", "uefn.game.stop", "uefn.player.wait", "uefn.log.expect"];
/// The window steps whose `project` names an island.
const ISLAND_TYPES: [&str; 4] = ["uefn.open_project", "uefn.launch", "uefn.restart", "uefn.wait_ready"];
/// The types [`run_step`]'s own table answers.
#[cfg(test)]
const STEP_TYPES: [&str; 11] = [
    "tool.call", "fortnite.servers", "notify.message", "pipeline.finish", "flow.choose", "ducky.prompt", "ducky.spawn", "flow.branch", "pipeline.agent", "ui.spotlight", "util.save_file",
];
/// `media::run`'s steps past its generators (`media::OUTPUT`).
#[cfg(test)]
const MEDIA_STEPS: [&str; 4] = ["uefn.import", "blender.open", "blender.render", "blender.export"];
const ISLAND_ASK_S: f64 = 30.0 * 60.0;
const ISLAND_CHOICES: usize = 20;
const SPOTLIGHT_LIMIT: Duration = Duration::from_secs(3600);

fn ok(result: Value) -> Fields {
    [("ok".to_string(), json!(true)), ("result".to_string(), result)].into_iter().collect()
}

fn fail(why: impl Into<String>) -> Fields {
    [("ok".to_string(), json!(false)), ("error".to_string(), json!(why.into()))].into_iter().collect()
}

fn stopped() -> Fields {
    [("ok".to_string(), json!(false)), ("stopped".to_string(), json!(true)), ("error".to_string(), json!(STOPPED))].into_iter().collect()
}

fn s(v: Option<&Value>) -> String {
    text(v).trim().to_string()
}

/// The first of these that is set ("" when none is).
fn first(values: &[Option<&Value>]) -> String {
    values.iter().flatten().find(|v| truthy(v)).map(|v| py_text(v)).unwrap_or_default().trim().to_string()
}

/// Wait for `work`, giving up as soon as the run is stopped (`uefn.until_stopped`).
fn until_stopped<F: std::future::Future>(run: &Runner, work: F) -> Option<F::Output> {
    run.block_on(async {
        let mut work = std::pin::pin!(work);
        loop {
            match tokio::time::timeout(Duration::from_millis(100), &mut work).await {
                Ok(done) => return Some(done),
                Err(_) if run.cancelled() => return None,
                Err(_) => continue,
            }
        }
    })
}

// --------------------------------------------------------------------------- files and models

/// `_node_folder`: this run's folder for one node's files.
pub fn node_folder(run: &Runner, node_id: &str) -> PathBuf {
    let (wid, rid) = run.live.clone().unwrap_or_else(|| ("adhoc".into(), chrono_stamp()));
    let nid = if node_id.is_empty() { "node" } else { node_id };
    let data_dir = run.api.repos.data_dir();
    run_folder(data_dir, &wid, &rid, nid).unwrap_or_else(|_| super::super::nodes::files::media_root(data_dir).join("adhoc"))
}

fn chrono_stamp() -> String {
    format!("{}", crate::store::now() as i64)
}

/// The model gateway's one answer (`llm::complete`: the node's model, else the app's
/// default, pictures scaled for the model).
fn complete(rt: &Handle, ask: models::Ask) -> Result<(String, String), String> {
    rt.block_on(super::super::llm::complete(&ask.model, &ask.system, &ask.prompt, &ask.images))
}

/// The steps that write into the node's folder (`_FOLDER_OPS`), Save file and the model steps.
pub fn folder_op(_api: &Api, rt: &Handle, ntype: &str, cfg: &Fields, values: &Fields, folder: &Path, data_dir: &Path) -> Option<Result<Fields, String>> {
    if ntype == "util.save_file" {
        return Some(super::super::nodes::files::save_file(cfg, values, data_dir));
    }
    glb::run(ntype, cfg, values, folder, data_dir)
        .or_else(|| images::run(ntype, cfg, values, folder, data_dir))
        .or_else(|| pdf::run(ntype, cfg, values, folder, data_dir))
        .or_else(|| models::run(ntype, cfg, values, folder, data_dir, &mut |ask| complete(rt, ask)))
}

// --------------------------------------------------------------------------- tools

/// `_invoke_tool`: a Rust tool, else a plugin host's (nested `prefix__tool` ones too).
/// `grant` is what the call may skip the card for, held while it runs (`grants`).
pub fn invoke_tool(rt: &Handle, name: &str, arguments: Value, grant: super::super::grants::Grant) -> Fields {
    let params = if name.contains("__") { arguments.get("params").filter(|p| p.is_object()).cloned().unwrap_or(arguments) } else { arguments };
    let held = super::super::grants::hold(grant);
    match rt.block_on(services::tool(name, params, held.identity(), Duration::from_secs(600))) {
        Ok(result) => services::tool_output(name, &result),
        Err(why) => fail(why),
    }
}

/// How much of a terminal a step's card shows (the card keeps the last 16,000 characters).
const TERMINAL_TAIL_CHARS: i64 = 16_000;

/// One `workflow_output` per card the step shows on: its terminal's text, as it prints.
pub fn terminal_output_events(targets: &[(String, String, String)], session: &str, output: &str) -> Vec<Value> {
    targets.iter().map(|(wid, run, node)| json!({"type": "workflow_output", "id": wid, "run": run, "node": node, "source": "terminal", "session_id": session, "output": output})).collect()
}

/// [`invoke_tool`], and while a `ducky_terminal_run` waits, its terminal's output goes to the
/// step's cards as it prints (the Python runner's live tail; the Rust port sent none, so a
/// long release step showed only a timer).
pub fn invoke_tool_shown(rt: &Handle, api: &std::sync::Arc<Api>, targets: &[(String, String, String)], name: &str, arguments: Value, grant: super::super::grants::Grant) -> Fields {
    let session = if name == "ducky_terminal_run" { text(arguments.get("session_id")).trim().to_string() } else { String::new() };
    if session.is_empty() || targets.is_empty() {
        return invoke_tool(rt, name, arguments, grant);
    }
    let send = {
        let (api, targets, session) = (std::sync::Arc::clone(api), targets.to_vec(), session);
        move |last: &mut String| {
            let output = text(crate::terminals::manager::MANAGER.read_output(&session, TERMINAL_TAIL_CHARS).get("output"));
            if output != *last {
                api.publish(terminal_output_events(&targets, &session, &output));
                *last = output;
            }
        }
    };
    let watcher = rt.spawn({
        let send = send.clone();
        async move {
            let mut last = String::new();
            loop {
                tokio::time::sleep(Duration::from_millis(700)).await;
                send(&mut last);
            }
        }
    });
    let called = invoke_tool(rt, name, arguments, grant);
    watcher.abort();
    // The last lines, printed after the final poll.
    send(&mut String::new());
    called
}

/// `tool.call`. A `ducky_terminal_run` command typed into this Local workflow is held as
/// its typed command, which `ducky_terminal_run` reads back (`grants::typed_command_approved`).
fn call_tool(run: &Runner, nid: &str, cfg: &Fields, payload: &Fields) -> Fields {
    let name = first(&[cfg.get("name"), payload.get("tool")]);
    if name.is_empty() {
        return fail("tool name required");
    }
    let mut raw = cfg.get("arguments").filter(|a| !a.is_null()).cloned();
    if raw.is_none() && cfg.get("arguments_json").is_some_and(truthy) {
        match serde_json::from_str::<Value>(&text(cfg.get("arguments_json"))) {
            Ok(v) => raw = Some(v),
            Err(e) => return fail(format!("bad arguments_json: {e}")),
        }
    }
    let raw = raw.unwrap_or_else(|| payload.get("arguments").filter(|a| truthy(a)).cloned().unwrap_or_else(|| json!({})));
    if !raw.is_object() {
        return fail("arguments must be an object");
    }
    if run.cancelled() {
        return fail(STOPPED);
    }
    let typed = super::super::grants::typed_command(&name, cfg, &raw, &run.typed_args, run.running_local());
    let mut called = invoke_tool_shown(&run.rt, &run.api, &run.log_targets(nid), &name, template(&raw, payload), run.grant(typed));
    super::track_opened_terminal(&run.terminals, &name, &called);
    let result = called.get("result").cloned().unwrap_or(Value::Null);
    let shown = match result.get("text") {
        Some(Value::String(t)) => t.clone(),
        _ => py_text(&result),
    };
    called.insert("outputs".into(), json!({"result": result, "text": shown}));
    called
}

// --------------------------------------------------------------------------- Fortnite servers

/// `servers.fortnite_status`: `{up, status, down}` from Epic's status page.
pub fn fortnite_status(summary: &Value) -> Value {
    let comps: Vec<&Value> = summary["components"].as_array().into_iter().flatten().filter(|c| c.is_object()).collect();
    let group = comps.iter().find(|c| truthy(&c["group"]) && text(c.get("name")).to_lowercase() == "fortnite");
    let gid = group.map(|g| text(g.get("id"))).unwrap_or_default();
    let parts: std::collections::HashMap<String, String> = comps.iter().filter(|c| !gid.is_empty() && text(c.get("group_id")) == gid).map(|c| (text(c.get("name")), text(c.get("status")))).collect();
    let mut down: Vec<String> = NEEDED.iter().filter(|n| parts.get(**n).is_some_and(|st| DOWN.contains(&st.as_str()))).map(|n| format!("{n}: {}", parts[*n].replace('_', " "))).collect();
    for row in summary["scheduled_maintenances"].as_array().into_iter().flatten().filter(|r| r.is_object()) {
        if !LIVE_MAINTENANCE.contains(&text(row.get("status")).as_str()) {
            continue;
        }
        let hit = row["components"].as_array().into_iter().flatten().any(|c| c.is_object() && (text(c.get("id")) == gid || text(c.get("group_id")) == gid));
        if hit {
            down.push(format!("Maintenance: {}", Some(text(row.get("name"))).filter(|n| !n.is_empty()).unwrap_or_else(|| "Fortnite maintenance".into())));
        }
    }
    if gid.is_empty() {
        down.push("Fortnite isn't on the status page".into());
    }
    let slow: Vec<&str> = NEEDED.iter().copied().filter(|n| parts.get(*n).map(String::as_str) == Some("degraded_performance")).collect();
    let status = if !down.is_empty() { format!("Down — {}", down.join("; ")) } else if !slow.is_empty() { format!("Up (slow: {})", slow.join(", ")) } else { "Up".into() };
    json!({"up": down.is_empty(), "status": status, "down": down})
}

async fn fetch_summary() -> Result<Value, String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().map_err(|e| e.to_string())?;
    let body = client.get(STATUS_URL).header("User-Agent", "UEFN-Ducky").header("Accept", "application/json").send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?.bytes().await.map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

fn number(raw: Option<&Value>, default: f64) -> Result<f64, String> {
    match raw {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(t)) if t.is_empty() => Ok(default),
        Some(v) => match as_number(v) {
            Num::I(i) => Ok(i as f64),
            Num::F(f) if f.is_finite() => Ok(f),
            _ => Err(String::new()),
        },
    }
}

/// `wait_for_servers`: check now; while down, again every `every_seconds` for up to `wait_minutes`.
fn servers(run: &Runner, cfg: &Fields) -> Fields {
    let wait_min = number(cfg.get("wait_minutes"), 60.0);
    let every = number(cfg.get("every_seconds").filter(|v| truthy(v)), 60.0);
    let (Ok(wait_min), Ok(every)) = (wait_min, every) else { return fail("Wait and Check every must be numbers.") };
    let (wait_min, every) = (wait_min.clamp(0.0, SERVERS_WAIT_CAP_MIN), every.max(15.0));
    let deadline = Instant::now() + Duration::from_secs_f64(wait_min * 60.0);
    let mut checks = 0;
    let found = loop {
        checks += 1;
        let found = match until_stopped(run, fetch_summary()) {
            Some(Ok(summary)) => fortnite_status(&summary),
            Some(Err(why)) => json!({"up": false, "status": format!("Couldn't reach the Epic status page ({why})"), "down": ["status page unreachable"]}),
            None => json!({"up": false, "status": "Stopped", "down": []}),
        };
        if found["up"] == true || run.cancelled() || Instant::now() >= deadline {
            break found;
        }
        let end = (Instant::now() + Duration::from_secs_f64(every)).min(deadline);
        while Instant::now() < end && !run.cancelled() {
            #[allow(clippy::disallowed_methods)] // a run is on its blocking thread
            std::thread::sleep(Duration::from_millis(200).min(end.saturating_duration_since(Instant::now())));
        }
    };
    let up = found["up"] == true;
    let mut step = ok(json!({"servers_up": up, "servers_status": found["status"], "checks": checks}));
    step.insert("branch".into(), json!(up));
    step.insert("outputs".into(), json!({"up": up, "status": found["status"]}));
    step
}

// --------------------------------------------------------------------------- chats

/// The chat a step asks in or posts to: the run's own.
fn run_chat(payload: &Fields) -> String {
    s(payload.get("caller_conv_id"))
}

/// `_files_as_attachments`: the pictures among the files, inline.
#[allow(clippy::disallowed_methods)] // the run's blocking thread
fn attachments(files: Option<&Value>) -> Vec<Value> {
    use base64::Engine;
    let mut out = Vec::new();
    for raw in files.and_then(Value::as_array).into_iter().flatten() {
        let path = PathBuf::from(path_of(raw));
        let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        if !IMAGE_EXTS.contains(&ext.as_str()) || !path.is_file() {
            continue;
        }
        let mime = match ext.as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            _ => "image/png",
        };
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        out.push(json!({"kind": "image", "name": name, "mime": mime, "data_base64": base64::engine::general_purpose::STANDARD.encode(bytes)}));
    }
    out
}

/// `_post_to_chat`: text and its pictures into a chat as the assistant. False: the chat is gone.
fn post_to_chat(run: &Runner, conv_id: &str, text_: &str, files: Option<&Value>) -> Result<bool, String> {
    let mut message = json!({"role": "assistant", "content": text_, "text": text_, "ts": crate::store::now()});
    let pictures = attachments(files);
    if !pictures.is_empty() {
        message["attachments"] = json!(pictures);
    }
    run.block_on(super::seat::post(&run.api, conv_id, message))
}

fn pipeline_finish(run: &Runner, cfg: &Fields, payload: &Fields) -> Fields {
    let caller = first(&[cfg.get("caller_conv_id"), payload.get("caller_conv_id")]);
    let message = [cfg.get("message"), payload.get("text"), payload.get("assistant_text")].into_iter().flatten().find(|v| truthy(v)).cloned().unwrap_or_else(|| json!("Workflow complete."));
    let said = py_text(&template(&message, payload));
    let files = payload.get("files").filter(|f| truthy(f)).cloned().unwrap_or_else(|| json!([]));
    if caller.is_empty() {
        return ok(json!({"posted": false, "text": said, "files": files}));
    }
    match post_to_chat(run, &caller, &said, Some(&files)) {
        Ok(true) => ok(json!({"posted": true, "caller_conv_id": caller, "text": said, "files": files})),
        Ok(false) => fail(format!("caller chat not found: {caller}")),
        Err(why) => fail(why),
    }
}

/// `notify.post`: the run's chat, else the "Workflow reports" chat (made once).
fn notify_post(run: &Runner, said: &str, cfg: &Fields, payload: &Fields) -> Result<Value, String> {
    let name = s(payload.get("workflow_name"));
    let body = if !name.is_empty() && cfg.get("heading") != Some(&Value::Bool(false)) { format!("**{name}**\n\n{said}") } else { said.to_string() };
    let caller = run_chat(payload);
    let title = Some(s(cfg.get("chat"))).filter(|c| !c.is_empty()).unwrap_or_else(|| REPORTS_CHAT.into());
    let found = run.block_on(super::seat::report(&run.api, &caller, &title, &body))?;
    Ok(json!({"message_chat_id": found["conv_id"], "message_chat": found["title"], "new_chat": found["created"] == true}))
}

fn message_me(run: &Runner, cfg: &Fields, inputs: &Fields, payload: &Fields) -> Fields {
    let said = py_text(inputs.get("message").unwrap_or(&Value::Null)).trim().to_string();
    if said.is_empty() {
        return fail("Message me has nothing to say: wire a text into Message or type one in its details.");
    }
    match notify_post(run, &said, cfg, payload) {
        Ok(sent) => {
            let mut step = ok(sent.clone());
            step.insert("outputs".into(), json!({"sent": true, "chat_id": sent["message_chat_id"]}));
            step
        }
        Err(why) => fail(why),
    }
}

/// `notify.on_failure`: the run failed; a Message me set to report failures that never ran says so.
pub fn on_failure(run: &Runner, nodes: &Fields, ran: &std::collections::HashSet<String>, order: &[Value], error: &str, payload: &Fields) {
    for (nid, node) in nodes {
        let cfg = node.get("config").and_then(Value::as_object).cloned().unwrap_or_default();
        if text(node.get("type")) != "notify.message" || !cfg.get("on_fail").is_some_and(truthy) || ran.contains(nid) {
            continue;
        }
        let failed = order.iter().rev().find(|st| st.get("ok") == Some(&Value::Bool(false))).cloned().unwrap_or_else(|| json!({}));
        let at = Some(text(failed.get("label"))).filter(|l| !l.is_empty()).or_else(|| Some(text(failed.get("type"))).filter(|t| !t.is_empty())).unwrap_or_else(|| "a step".into());
        let why = Some(error.to_string()).filter(|e| !e.is_empty()).or_else(|| Some(text(failed.get("error"))).filter(|e| !e.is_empty())).unwrap_or_else(|| "it failed".into());
        if let Err(problem) = notify_post(run, &format!("❌ The run stopped at **{at}**: {why}"), &cfg, payload) {
            eprintln!("could not post the workflow failure message: {problem}");
        }
        return;
    }
}

/// `_ask_chat`: one question in the run's chat, and wait: (picked option id, typed note).
/// The card goes to the windows as `ask_user`, as Python's `panel_rpc` sent it.
fn ask_chat(run: &Runner, payload: &Fields, title: &str, prompt: &str, options: &[(String, String)], timeout_s: f64) -> Result<(String, String), String> {
    let chat = run_chat(payload);
    if chat.is_empty() {
        return Err(format!("{title}: needs a chat to ask in. Run it from a chat or press play in the editor."));
    }
    let question = json!({"id": "choice", "prompt": if prompt.is_empty() { title } else { prompt }, "allow_free_text": true, "required": true,
        "options": options.iter().map(|(id, label)| json!({"id": id, "label": label})).collect::<Vec<_>>()});
    let params = json!({"conv_id": chat, "title": title, "questions": [question]}).as_object().cloned().unwrap_or_default();
    let asked = crate::tools::panel::ui::panel_rpc(&run.api, "ask_user", params, Duration::from_secs_f64(timeout_s.max(1.0)));
    let out = until_stopped(run, asked).ok_or(STOPPED.to_string())?;
    if out["timed_out"] == true || out["error"] == "timeout" {
        return Err(format!("{title}: no answer in {} min.", (timeout_s / 60.0).round()));
    }
    if out["error"] == "panel not open" {
        return Err(format!("{title}: needs a chat to ask in, and Ducky's panel isn't open."));
    }
    if out.get("error").is_some_and(truthy) {
        return Err(format!("{title}: {}", py_text(&out["error"])));
    }
    let answer = &out["answers"]["choice"];
    if out["skipped_all"] == true || answer["skipped"] == true {
        return Ok((String::new(), text(answer.get("text"))));
    }
    let picked = answer["selected"].as_array().and_then(|a| a.first()).map(crate::store::pyjson::pystr).unwrap_or_default();
    Ok((picked, text(answer.get("text")).trim().to_string()))
}

/// `_choose_node`: show the pictures, then Use this (True), Try again (False) or Stop.
fn choose(run: &Runner, cfg: &Fields, values: &Fields, payload: &Fields) -> Fields {
    let title = Some(s(cfg.get("title"))).filter(|t| !t.is_empty()).unwrap_or_else(|| "Choose".into());
    let labels: Vec<String> = match cfg.get("options") {
        Some(Value::Array(items)) => items.iter().map(|i| crate::store::pyjson::pystr(i).trim().to_string()).collect(),
        other => text(other).split(',').map(|p| p.trim().to_string()).collect(),
    };
    let options: Vec<(String, String)> = CHOICES.iter().enumerate().map(|(i, (id, default))| (id.to_string(), labels.get(i).filter(|l| !l.is_empty()).cloned().unwrap_or_else(|| default.to_string()))).collect();
    let minutes = match as_number(cfg.get("timeout_min").filter(|v| truthy(v)).unwrap_or(&json!(60))) {
        Num::F(f) if !f.is_finite() => 60.0,
        Num::F(f) => f.clamp(1.0, CHOOSE_WAIT_CAP_MIN),
        Num::I(i) => (i as f64).clamp(1.0, CHOOSE_WAIT_CAP_MIN),
    };
    let files: Vec<Value> = match values.get("images") {
        Some(Value::Array(items)) => items.iter().filter(|f| truthy(f)).cloned().collect(),
        Some(one) if truthy(one) => vec![one.clone()],
        _ => Vec::new(),
    };
    let message = Some(as_text(values.get("message").unwrap_or(&Value::Null))).filter(|m| !m.is_empty()).unwrap_or_else(|| py_text(&template(&json!(text(cfg.get("message"))), payload)));
    let chat = run_chat(payload);
    if !chat.is_empty() && (!files.is_empty() || !message.is_empty()) {
        let _ = post_to_chat(run, &chat, if message.is_empty() { &title } else { &message }, Some(&json!(files)));
    }
    let (choice, note) = match ask_chat(run, payload, &title, &message, &options, minutes * 60.0) {
        Ok(found) => found,
        Err(why) if why == STOPPED => return stopped(),
        Err(why) => return fail(why),
    };
    if choice != "use" && choice != "retry" {
        run.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut out = stopped();
        out.insert("outputs".into(), json!({"choice": "stop", "note": note}));
        return out;
    }
    let outputs = json!({"choice": choice, "note": note});
    let mut step = ok(outputs.clone());
    step.insert("branch".into(), json!(choice == "use"));
    step.insert("outputs".into(), outputs);
    step
}

// --------------------------------------------------------------------------- agents

fn run_message(run: &Runner, conv_id: &str, said: &str, cfg: &Fields, parent: &str) -> Result<String, String> {
    let mode = Some(s(cfg.get("mode"))).filter(|m| !m.is_empty()).unwrap_or_else(|| "agent".into());
    let out = run.block_on(services::method(&run.api, "send_message", json!({"conv_id": conv_id, "text": said, "mode": mode, "model": s(cfg.get("model")), "parent_conv_id": parent})))?;
    if out.get("ok") == Some(&Value::Bool(false)) {
        return Err(s(out.get("error")));
    }
    Ok(text(out.get("run_id")))
}

fn prompt_ducky(run: &Runner, cfg: &Fields, payload: &Fields) -> Fields {
    let conv_id = first(&[cfg.get("conv_id"), cfg.get("chat_id"), payload.get("conv_id")]);
    let said = first(&[cfg.get("prompt"), payload.get("prompt")]);
    if conv_id.is_empty() {
        return fail("conv_id required");
    }
    match run_message(run, &conv_id, &said, cfg, "") {
        Ok(run_id) => ok(json!({"conv_id": conv_id, "run_id": run_id})),
        Err(why) => fail(why),
    }
}

fn spawn_ducky(run: &Runner, cfg: &Fields, payload: &Fields) -> Fields {
    let title = Some(first(&[cfg.get("title"), payload.get("title")])).filter(|t| !t.is_empty()).unwrap_or_else(|| "Automation".into());
    let style = Some(s(cfg.get("ducky_style"))).filter(|t| !t.is_empty()).unwrap_or_else(|| "classic".into());
    let made = match run.block_on(services::method(&run.api, "create_conversation", json!({"folder_id": "", "title": title, "ducky_style": style}))) {
        Ok(made) if made.get("ok") != Some(&Value::Bool(false)) => made,
        Ok(made) => return fail(s(made.get("error"))),
        Err(why) => return fail(why),
    };
    let conv_id = Some(text(made.get("id"))).filter(|i| !i.is_empty()).unwrap_or_else(|| text(made["conversation"].get("id")));
    let said = first(&[cfg.get("prompt"), payload.get("prompt")]);
    let mut run_id = String::new();
    if !said.is_empty() {
        match run_message(run, &conv_id, &said, cfg, &run_chat(payload)) {
            Ok(id) => run_id = id,
            Err(why) => return fail(why),
        }
    }
    ok(json!({"conv_id": conv_id, "run_id": run_id}))
}

/// `_pipeline_agent`: seat a ducky (this run's, a named one, a profile in the run's group,
/// or a new one), give it the prompt and the run's files, and wait for its answer.
fn pipeline_agent(run: &Runner, cfg: &Fields, payload: &mut Fields) -> Fields {
    let node_id = s(cfg.get("_seat"));
    let context = text(cfg.get("context"));
    let ducky = first(&[cfg.get("ducky"), cfg.get("profile_id"), payload.get("ducky")]);
    let existing = ducky.starts_with("chat:");
    let seats = payload.get("_agent_seats").and_then(Value::as_object).cloned().unwrap_or_default();
    let seat = if !node_id.is_empty() && seats.contains_key(&node_id) && !existing {
        Ok(seats[&node_id].clone())
    } else {
        let asked = json!({"ducky": ducky, "title": s(cfg.get("title")), "model": s(cfg.get("model")), "workflow_name": s(payload.get("workflow_name")),
            "caller_conv_id": run_chat(payload), "group_id": s(payload.get("group_id")), "group_folder_id": s(payload.get("group_folder_id"))});
        run.block_on(super::seat::seat(&run.api, &asked))
    };
    let seat = match seat {
        Ok(seat) if seat.get("ok") != Some(&Value::Bool(false)) => seat,
        Ok(seat) => return fail(s(seat.get("error"))),
        Err(why) => return fail(why),
    };
    let conv_id = s(seat.get("conv_id"));
    if conv_id.is_empty() {
        return fail("group_invite did not return a member");
    }
    for key in ["group_id", "group_folder_id"] {
        if seat.get(key).is_some_and(truthy) && !payload.get(key).is_some_and(truthy) {
            payload.insert(key.into(), seat[key].clone());
        }
    }
    if !node_id.is_empty() && !existing {
        let mut seats = seats.clone();
        seats.insert(node_id.clone(), seat.clone());
        payload.insert("_agent_seats".into(), Value::Object(seats));
    }
    let mut said = py_text(&template(&json!(first(&[cfg.get("prompt"), payload.get("prompt")])), payload));
    if !context.trim().is_empty() {
        said = if said.trim().is_empty() { context.trim().to_string() } else { format!("{said}\n\n{}", context.trim()) };
    }
    let timeout = number(cfg.get("timeout_sec").filter(|v| truthy(v)), 180.0).unwrap_or(180.0).clamp(1.0, AGENT_WAIT_CAP_S);
    let caller = run_chat(payload);
    let wait = json!({
        "conv_id": conv_id, "text": said, "mode": Some(s(cfg.get("mode"))).filter(|m| !m.is_empty()).unwrap_or_else(|| "agent".into()),
        "model": s(cfg.get("model")), "timeout_sec": timeout, "parent": if existing { String::new() } else { caller.clone() },
        "started_by": if existing { Value::Null } else { json!(caller) }, "attachments": attachments(payload.get("files")),
        "files": payload.get("files").cloned().unwrap_or_else(|| json!([])), "run_folders": payload.get("_run_folders").cloned().unwrap_or_else(|| json!([])),
        "allow_web": matches!(cfg.get("allow_web"), Some(Value::Bool(true))) || ["true", "yes"].contains(&text(cfg.get("allow_web")).as_str()),
        "artifact_dir": s(payload.get("artifact_dir")),
    });
    let answered = match until_stopped(run, super::seat::run_and_wait(&run.api, &wait)) {
        Some(answer) => answer,
        None => {
            // Stop stops the ducky too, not only the wait.
            let _ = run.block_on(services::method(&run.api, "cancel_agent", json!({"conv_id": conv_id})));
            return stopped();
        }
    };
    let wait = match answered {
        Ok(w) => w,
        Err(why) => return fail(why),
    };
    if text(wait.get("status")) != "done" {
        if let Some(Value::Object(seats)) = payload.get_mut("_agent_seats") {
            seats.remove(&node_id);
        }
        let mut out = fail(Some(s(wait.get("error"))).filter(|e| !e.is_empty()).or_else(|| Some(s(wait.get("status"))).filter(|e| !e.is_empty())).unwrap_or_else(|| "agent failed".into()));
        let mut result = wait.as_object().cloned().unwrap_or_default();
        result.insert("conv_id".into(), json!(conv_id));
        out.insert("result".into(), Value::Object(result));
        return out;
    }
    let said_back = text(wait.get("assistant_text"));
    let archive_if = s(cfg.get("archive_if"));
    if !archive_if.is_empty() && !existing && said_back.contains(&archive_if) {
        let target = Some(s(seat.get("group_id"))).filter(|g| !g.is_empty()).unwrap_or_else(|| conv_id.clone());
        let _ = run.block_on(services::method(&run.api, "move_conversation", json!({"conv_id": target, "folder_id": "__archive__"})));
        if let Some(Value::Object(seats)) = payload.get_mut("_agent_seats") {
            seats.remove(&node_id);
        }
    }
    ok(json!({
        "conv_id": conv_id, "assistant_text": said_back, "text": said_back, "files": wait.get("files").cloned().unwrap_or_else(|| json!([])),
        "agent_group_id": seat.get("group_id").cloned().unwrap_or(json!("")), "agent_group_folder_id": seat.get("group_folder_id").cloned().unwrap_or(json!("")),
    }))
}

/// `_agent_decides`.
pub fn agent_decides(said: &str, equals: &str) -> bool {
    let low = said.trim().to_lowercase();
    if !equals.is_empty() {
        return low.contains(&equals.to_lowercase()) || low == equals.to_lowercase();
    }
    let words: Vec<&str> = low.split_whitespace().collect();
    let padded = format!(" {low} ");
    let has = |t: &&str| words.contains(t) || padded.contains(&format!(" {t} "));
    if NO.iter().any(&has) {
        return false;
    }
    if YES.iter().any(has) {
        return true;
    }
    !low.is_empty()
}

fn agent_branch(run: &Runner, cfg: &Fields, payload: &mut Fields) -> Fields {
    let mut judge = pipeline_agent(run, cfg, payload);
    if judge.get("ok") != Some(&Value::Bool(true)) {
        judge.insert("branch".into(), json!(false));
        return judge;
    }
    let mut result = judge.get("result").and_then(Value::as_object).cloned().unwrap_or_default();
    let said = text(result.get("text"));
    let branch = agent_decides(&said, &text(cfg.get("equals")));
    result.insert("branch".into(), json!(branch));
    result.insert("judge_text".into(), json!(said));
    let mut step = ok(Value::Object(result));
    step.insert("branch".into(), json!(branch));
    step
}

// --------------------------------------------------------------------------- UEFN, play tests, spotlight

/// `_uefn_projects`: Ducky's UEFN islands as (name, path), from the Projects list.
pub fn island_rows(listed: &Value) -> Vec<(String, String)> {
    listed["projects"].as_array().into_iter().flatten().filter(|row| row["kind"] == crate::api::project_paths::UEFN).filter_map(|row| {
        let path = text(row.get("path")).trim().to_string();
        if path.is_empty() {
            return None;
        }
        let name = Some(text(row.get("name")).trim().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| {
            path.replace('\\', "/").trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_string()
        });
        Some((name, path))
    }).collect()
}

fn islands(run: &Runner) -> Vec<(String, String)> {
    island_rows(&run.block_on(services::method(&run.api, "list_known_projects", json!({}))).unwrap_or(Value::Null))
}

/// `_match_island`: the island a name or path means (no case), else "".
pub fn match_island(value: &str, islands: &[(String, String)]) -> String {
    let want = value.trim().trim_matches('"').replace('\\', "/").trim_end_matches('/').to_lowercase();
    for (name, path) in islands {
        let norm = path.replace('\\', "/").trim_end_matches('/').to_lowercase();
        let last = norm.rsplit('/').next().unwrap_or_default().to_string();
        if want == name.to_lowercase() || want == norm || want == last {
            return path.clone();
        }
    }
    String::new()
}

/// `_pick_island` past its "a path that exists" case: a name, or empty to ask the run's
/// chat which island (`ask` gets the choices).
pub fn choose_island(typed: &str, islands: &[(String, String)], ask: impl FnOnce(&[(String, String)]) -> Result<(String, String), String>) -> Result<String, String> {
    if !typed.is_empty() {
        let path = match_island(typed, islands);
        if path.is_empty() {
            let names: Vec<&str> = islands.iter().map(|(name, _)| name.as_str()).collect();
            let names = if names.is_empty() { "none found".to_string() } else { names.join(", ") };
            return Err(format!("Open UEFN project: no UEFN island called {} (Ducky has: {names}).", crate::store::pyjson::repr(&json!(typed))));
        }
        return Ok(path);
    }
    if islands.is_empty() {
        return Err("Open UEFN project: Ducky knows no UEFN islands to pick from.".into());
    }
    let options: Vec<(String, String)> = islands.iter().take(ISLAND_CHOICES).enumerate().map(|(i, (name, _))| (i.to_string(), name.clone())).collect();
    let (picked, said) = ask(&options)?;
    if !picked.is_empty() && picked.chars().all(|c| c.is_ascii_digit()) {
        if let Some((_, path)) = picked.parse::<usize>().ok().and_then(|i| islands.get(i)) {
            return Ok(path.clone());
        }
    }
    let path = if said.is_empty() { String::new() } else { match_island(&said, islands) };
    if path.is_empty() {
        return Err("Open UEFN project: no island was picked.".into());
    }
    Ok(path)
}

/// The Project pin of Open UEFN project: an island's name or path, or empty to ask which.
fn pick_island(run: &Runner, value: &Value, payload: &Fields) -> Result<String, String> {
    let typed = as_text(value).trim().to_string();
    if !typed.is_empty() && Path::new(&typed).exists() {
        return Ok(typed);
    }
    choose_island(&typed, &islands(run), |options| ask_chat(run, payload, "Which island?", "Which UEFN island should this go into?", options, ISLAND_ASK_S))
}

/// A project typed into a window step: a folder as it is, an island's name as its folder.
fn typed_island(run: &Runner, typed: &str) -> String {
    if typed.is_empty() || Path::new(typed).exists() {
        return typed.to_string();
    }
    Some(match_island(typed, &islands(run))).filter(|p| !p.is_empty()).unwrap_or_else(|| typed.to_string())
}

/// `_uefn_node` and the play-test nodes: `agent_host`'s `workflow_uefn_step`.
fn uefn_step(run: &Runner, ntype: &str, cfg: &Fields, values: &Fields, payload: &Fields) -> Fields {
    let mut args = json!({"type": ntype, "config": cfg, "payload": {"log_offset": payload.get("log_offset")}});
    if ntype == "uefn.open_project" && values.contains_key("project") {
        // Wired (or set as {{spec.island}}): a name, a path, or empty to ask which island.
        match pick_island(run, values.get("project").unwrap_or(&Value::Null), payload) {
            Ok(path) => args["config"]["project"] = json!(path),
            Err(why) if why == STOPPED => return stopped(),
            Err(why) => return fail(why),
        }
    } else if ISLAND_TYPES.contains(&ntype) {
        args["config"]["project"] = json!(typed_island(run, &s(cfg.get("project"))));
    }
    match ntype {
        "uefn.player.wait" => args["config"]["timeout"] = json!(number(cfg.get("timeout").filter(|v| truthy(v)), 60.0).unwrap_or(60.0).clamp(1.0, PLAYER_WAIT_CAP_S)),
        "uefn.log.expect" => args["config"]["timeout"] = json!(number(cfg.get("timeout").filter(|v| truthy(v)), 30.0).unwrap_or(30.0).clamp(1.0, LOG_WAIT_CAP_S)),
        _ => {}
    }
    let Some(found) = until_stopped(run, services::method(&run.api, "workflow_uefn_step", args)) else { return stopped() };
    let result = match found {
        Ok(result) => result,
        Err(why) => return fail(why),
    };
    // The play nodes answer a whole step; the window nodes their result.
    if PLAY_TYPES.contains(&ntype) {
        return result.as_object().cloned().unwrap_or_else(|| fail("step failed"));
    }
    let good = result.get("ok").is_some_and(truthy);
    let mut step: Fields = [("ok".to_string(), json!(good)), ("result".to_string(), result.clone())].into_iter().collect();
    if !good {
        step.insert("error".into(), json!(Some(s(result.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "step failed".into())));
    }
    step
}

/// `_spotlight_node`: the desktop spotlight (`ducky_ui_show`).
fn spotlight(run: &Runner, cfg: &Fields, inputs: &Fields) -> Fields {
    let mut args = json!({
        "window": Some(first(&[inputs.get("window"), cfg.get("window")])).filter(|w| !w.is_empty()).unwrap_or_else(|| "uefn".into()),
        "title": first(&[inputs.get("title"), cfg.get("title")]), "body": first(&[inputs.get("body"), cfg.get("body")]),
        "click": cfg.get("click").is_some_and(truthy),
        "wait": !matches!(cfg.get("wait"), Some(Value::Bool(false))) && !["0", "false"].contains(&text(cfg.get("wait")).as_str()) && cfg.get("wait") != Some(&json!(0)),
    });
    let raw_steps = s(cfg.get("steps"));
    if raw_steps.is_empty() {
        args["box"] = json!({"x": cfg.get("x"), "y": cfg.get("y"), "w": cfg.get("w"), "h": cfg.get("h")});
    } else {
        match serde_json::from_str::<Value>(&raw_steps) {
            Ok(Value::Array(steps)) => args["steps"] = Value::Array(steps),
            Ok(_) => return fail("steps must be a JSON list"),
            Err(e) => return fail(e.to_string()),
        }
    }
    // `panel_ui.show`, the function behind `ducky_ui_show`.
    let shown = services::tool("ducky_ui_show", args, json!({}), SPOTLIGHT_LIMIT);
    let Some(found) = until_stopped(run, shown) else { return stopped() };
    match found.map(|said| crate::agent_host::uefn_window::tool_answer(&said)) {
        Ok(out) if out.is_object() && !out.get("error").is_some_and(truthy) => {
            let mut step = ok(out.clone());
            step.insert("outputs".into(), json!({"reason": text(out.get("reason")), "step": out.get("step").filter(|v| truthy(v)).cloned().unwrap_or(json!(1))}));
            step
        }
        Ok(out) => fail(Some(s(out.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "spotlight failed".into())),
        Err(why) => fail(why),
    }
}

// --------------------------------------------------------------------------- plugins

/// A plugin's own step (`plugin.get_handler(type)(ctx)`), run by the plugin host that owns it.
fn plugin_step(run: &Runner, node: &Value, ntype: &str, cfg: &Fields, values: &Fields, payload: &Fields) -> Fields {
    match until_stopped(run, crate::tools::panel::ask_first::approve_step(&run.run_chat, ntype, cfg, values)) {
        Some(Ok(())) => {}
        Some(Err(why)) => return fail(why),
        None => return stopped(),
    }
    let pid = text(run.specs.get(ntype).and_then(|s| s.get("plugin_id")));
    let ctx = json!({
        "config": cfg, "payload": payload, "node": node, "inputs": values,
        "kind": if truthy(payload.get("caller_conv_id").unwrap_or(&Value::Null)) { "pipeline" } else { "automation" },
        "files": payload.get("files").filter(|f| truthy(f)).cloned().unwrap_or_else(|| json!([])),
        "artifact_dir": s(payload.get("artifact_dir")),
    });
    let Some(found) = until_stopped(run, services::plugin_op(&pid, "run_node", json!({"type": ntype, "ctx": ctx}), Duration::from_secs(3600))) else { return stopped() };
    let result = match found {
        Ok(r) => r,
        Err(why) => return fail(why),
    };
    if result.get("ok") == Some(&Value::Bool(false)) {
        let mut out = fail(Some(s(result.get("error"))).filter(|e| !e.is_empty()).unwrap_or_else(|| "plugin node failed".into()));
        out.insert("result".into(), result);
        return out;
    }
    ok(result)
}

// --------------------------------------------------------------------------- the table

const SEAT_KEYS: [&str; 3] = ["_agent_seats", "group_id", "group_folder_id"];

/// An agent step sees the seats this run already made and keeps the ones it adds.
fn with_seats(run: &mut Runner, ctx: &Fields, step: impl FnOnce(&Runner, &mut Fields) -> Fields) -> Fields {
    let mut payload = ctx.clone();
    for (k, v) in &run.seats {
        payload.insert(k.clone(), v.clone());
    }
    let done = step(run, &mut payload);
    for key in SEAT_KEYS {
        if let Some(v) = payload.get(key) {
            run.seats.insert(key.into(), v.clone());
        }
    }
    done
}

/// Whether [`run_step`] answers this built-in type itself (a plugin's own types aside): the
/// tests hold every built-in step against it.
#[cfg(test)]
pub fn answers(ntype: &str) -> bool {
    let uefn = (UEFN_TYPES.contains(&ntype) || PLAY_TYPES.contains(&ntype)) && crate::agent_host::play::answers(ntype);
    uefn || STEP_TYPES.contains(&ntype)
        || [&super::super::nodes::glb::TYPES[..], &images::TYPES[..], &pdf::TYPES[..], &models::TYPES[..]].iter().any(|types| types.contains(&ntype))
        || super::media::OUTPUT.iter().any(|(t, _)| *t == ntype)
        || MEDIA_STEPS.contains(&ntype)
}

/// The step types of this file, or None when `ntype` isn't one of them.
pub fn run_step(run: &mut Runner, node: &Value, ntype: &str, cfg: &Fields, ctx: &Fields, values: &Fields) -> Option<Fields> {
    let nid = text(node.get("id"));
    if super::super::nodes::glb::TYPES.contains(&ntype) || images::TYPES.contains(&ntype) || pdf::TYPES.contains(&ntype) || models::TYPES.contains(&ntype) || ntype == "util.save_file" {
        let folder = node_folder(run, &nid);
        let data_dir = run.api.repos.data_dir().to_path_buf();
        let done = folder_op(&run.api, &run.rt, ntype, cfg, values, &folder, &data_dir)?;
        return Some(done.unwrap_or_else(fail));
    }
    if let Some(media) = super::media::run(run, node, ntype, cfg, values) {
        return Some(media);
    }
    Some(match ntype {
        "tool.call" => call_tool(run, &nid, cfg, ctx),
        "fortnite.servers" => servers(run, cfg),
        "notify.message" => message_me(run, cfg, values, ctx),
        "pipeline.finish" => pipeline_finish(run, cfg, ctx),
        "flow.choose" => choose(run, cfg, values, ctx),
        "ducky.prompt" => prompt_ducky(run, cfg, ctx),
        "ducky.spawn" => spawn_ducky(run, cfg, ctx),
        "flow.branch" => {
            let mut seat = cfg.clone();
            seat.insert("_seat".into(), json!(nid));
            with_seats(run, ctx, |run, payload| agent_branch(run, &seat, payload))
        }
        "pipeline.agent" => {
            let mut seat = cfg.clone();
            seat.insert("_seat".into(), json!(nid));
            seat.insert("context".into(), json!(as_text(values.get("context").unwrap_or(&Value::Null))));
            let mut step = with_seats(run, ctx, |run, payload| pipeline_agent(run, &seat, payload));
            let done = step.get("result").and_then(Value::as_object).cloned().unwrap_or_default();
            let data_dir = run.api.repos.data_dir().to_path_buf();
            let files: Vec<Value> = done.get("files").and_then(Value::as_array).into_iter().flatten().filter_map(|f| f.get("path").and_then(Value::as_str)).map(|p| with_url(&data_dir, &file_ref(p, &kind_of(p, "file")))).collect();
            step.insert("outputs".into(), json!({"text": text(done.get("text")), "files": files}));
            step
        }
        "ui.spotlight" => spotlight(run, cfg, values),
        t if UEFN_TYPES.contains(&t) || PLAY_TYPES.contains(&t) => uefn_step(run, t, cfg, values, ctx),
        _ => {
            let spec = run.specs.get(ntype)?;
            let starter = spec.get("role").and_then(Value::as_str) == Some("starter") || ntype.starts_with("start.") || text(ctx.get("_trigger_id")) == ntype;
            if starter || text(spec.get("plugin_id")).is_empty() {
                return None;
            }
            plugin_step(run, node, ntype, cfg, values, ctx)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_page_reads_like_python() {
        let summary = json!({"components": [
            {"id": "g", "name": "Fortnite", "group": true},
            {"name": "Login", "group_id": "g", "status": "operational"},
            {"name": "Matchmaking", "group_id": "g", "status": "major_outage"},
            {"name": "Game Services", "group_id": "g", "status": "degraded_performance"}]});
        assert_eq!(fortnite_status(&summary), json!({"up": false, "status": "Down — Matchmaking: major outage", "down": ["Matchmaking: major outage"]}));
        let empty = fortnite_status(&json!({}));
        assert_eq!(empty["status"], "Down — Fortnite isn't on the status page");
    }

    #[test]
    fn a_terminal_step_tells_each_card_its_output() {
        // The chat card drops `source: "log"` (a code step's log) and keeps the rest per node.
        let targets = [("wf".to_string(), "r1".to_string(), "tests".to_string()), ("parent".to_string(), "r0".to_string(), "call".to_string())];
        let events = terminal_output_events(&targets, "s1", "3 passed");
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], json!({"type": "workflow_output", "id": "wf", "run": "r1", "node": "tests", "source": "terminal", "session_id": "s1", "output": "3 passed"}));
        assert_eq!(events[1]["node"], "call");
    }

    #[test]
    fn judges_answers() {
        assert!(!agent_decides("No it fails", ""));
        // Python's quirk, kept: words split at spaces only, so "No," is not "no".
        assert!(agent_decides("No, it fails", ""));
        assert!(agent_decides("Yes ship it", ""));
        assert!(agent_decides("anything", ""));
        assert!(agent_decides("PASSED", "pass"));
    }

    fn known() -> Vec<(String, String)> {
        vec![("Demolish".into(), "C:/Islands/Demolish".into()), ("Tycoon".into(), "D:\\Work\\Tycoony\\".into())]
    }

    #[test]
    fn only_uefn_islands_are_offered_and_a_nameless_one_goes_by_its_folder() {
        let listed = json!({"projects": [
            {"kind": "uefn", "name": "Demolish", "path": "C:/Islands/Demolish"},
            {"kind": "folder", "name": "Notes", "path": "C:/Notes"},
            {"kind": "uefn", "name": "", "path": "C:\\Islands\\Smash\\"},
            {"kind": "uefn", "name": "Lost", "path": ""}]});
        assert_eq!(island_rows(&listed), vec![("Demolish".to_string(), "C:/Islands/Demolish".to_string()), ("Smash".to_string(), "C:\\Islands\\Smash\\".to_string())]);
        assert!(island_rows(&Value::Null).is_empty());
    }

    #[test]
    fn an_island_is_found_by_its_name_folder_or_path_in_any_case() {
        assert_eq!(match_island("demolish", &known()), "C:/Islands/Demolish");
        assert_eq!(match_island("\"c:\\islands\\demolish\\\"", &known()), "C:/Islands/Demolish");
        assert_eq!(match_island("TYCOONY", &known()), "D:\\Work\\Tycoony\\");
        assert_eq!(match_island("Other", &known()), "");
    }

    #[test]
    fn a_named_island_needs_no_question_and_an_unknown_name_lists_the_islands() {
        let never = |_: &[(String, String)]| -> Result<(String, String), String> { panic!("a named island asks nothing") };
        assert_eq!(choose_island("Tycoon", &known(), never), Ok("D:\\Work\\Tycoony\\".to_string()));
        assert_eq!(choose_island("Nope", &known(), never), Err("Open UEFN project: no UEFN island called 'Nope' (Ducky has: Demolish, Tycoon).".to_string()));
        assert_eq!(choose_island("", &[], never), Err("Open UEFN project: Ducky knows no UEFN islands to pick from.".to_string()));
    }

    #[test]
    fn an_empty_project_asks_which_island_and_takes_the_pick_or_the_typed_name() {
        let mut offered = Vec::new();
        let picked = choose_island("", &known(), |options| {
            offered = options.to_vec();
            Ok(("1".into(), String::new()))
        });
        assert_eq!(picked, Ok("D:\\Work\\Tycoony\\".to_string()));
        assert_eq!(offered, vec![("0".to_string(), "Demolish".to_string()), ("1".to_string(), "Tycoon".to_string())]);
        assert_eq!(choose_island("", &known(), |_| Ok((String::new(), "demolish".into()))), Ok("C:/Islands/Demolish".to_string()));
        assert_eq!(choose_island("", &known(), |_| Ok(("9".into(), String::new()))), Err("Open UEFN project: no island was picked.".to_string()));
        assert_eq!(choose_island("", &known(), |_| Err(STOPPED.to_string())), Err(STOPPED.to_string()));
    }

    /// A step that asks for a panel method nobody serves ends in `NOT_HERE`.
    #[test]
    fn every_panel_method_a_step_asks_for_is_served() {
        let all = crate::api::methods();
        let mine = include_str!("steps.rs");
        let mine = &mine[..mine.find("\nmod tests {").expect("the tests module")];
        let mut asked = Vec::new();
        for source in [mine, include_str!("seat.rs")] {
            for piece in source.split("services::method(").skip(1) {
                // Only a name written in the call itself; a name in a variable is skipped.
                let Some(quote) = piece.find('"') else { continue };
                if piece[..quote].contains([';', '\n', ')']) {
                    continue;
                }
                let rest = &piece[quote + 1..];
                asked.push(rest[..rest.find('"').expect("a closing quote")].to_string());
            }
        }
        assert!(asked.iter().any(|m| m == "workflow_uefn_step") && asked.iter().any(|m| m == "list_known_projects"), "{asked:?}");
        let missing: Vec<&String> = asked.iter().filter(|m| !all.contains_key(m.as_str())).collect();
        assert!(missing.is_empty(), "no panel method for {missing:?}");
    }

    #[test]
    fn every_uefn_step_type_has_its_answer() {
        for ntype in UEFN_TYPES.iter().chain(PLAY_TYPES.iter()) {
            assert!(answers(ntype), "{ntype}");
        }
        assert!(answers("blender.render") && answers("image.generate") && answers("pdf.text"));
        assert!(!answers("start.manual") && !answers("discord.message"));
    }
}
