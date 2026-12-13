//! The `sandbox_*` agent tools (`backend/tools/core/sandbox_tools.py`): the refusals and the
//! Allow card first, in the calling agent's chat, then the work through [`super::call`].
//!
//! The card ([`ask_to_run`]) goes through the windows' question broker as `ducky_ask_user`
//! does (the broker the panel answers); no card when the chat allows sandbox commands or
//! everything ([`skips_card`]). A workflow's grants never count here: Python's sandbox card
//! ignores them (only `ducky_terminal_run` honours them).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

// ponytail: hung off this file so `sandbox/mod.rs` stays untouched; move to mod.rs when it next changes.
#[path = "agent_reads.rs"]
pub mod agent_reads;
#[path = "agent_actions.rs"]
pub mod agent_actions;
// ponytail: `sandbox/mod.rs` doesn't declare `operations` (S6.18) yet, so it is mounted here,
// with `vm` in scope for its `super::vm` imports. Delete these three lines once mod.rs
// declares `pub mod operations;` and point `agent_actions` at `crate::sandbox::operations`.
#[path = "operations.rs"]
pub mod operations;
use super::vm;
// The skill's examples (sandbox_projects.md) checked against these tools' schemas (S8.48).
#[cfg(test)]
#[path = "projects_skill_tests.rs"]
mod projects_skill_tests;

use operations::Operations;
use super::policy::refusal;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::terminals::tools::early_return_hint;
use crate::tools::core::{arg_bool, arg_str, text, tool_json};
use crate::tools::panel::ask::{ask as ask_user, normalize};
use crate::tools::panel::permission::{allow_sandbox, allows_sandbox, Kv};
use crate::tools::Run;

const NO_CHAT: &str = "A sandbox belongs to a chat, and this call has no chat.";
const NO_CARD: &str = "The approval card could not be shown.";
// ponytail: the card waits as long as `ducky_ask_user` would; Stop or the chat moving on ends it sooner.
const CARD_WAIT: Duration = Duration::from_secs(24 * 3600);

macro_rules! table {
    ($($name:ident,)*) => {
        HashMap::from([$((stringify!($name), (|args, who| Box::pin($name(args, who))) as Run),)*])
    };
}

/// The agent tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    table! {
        sandbox_open,
        sandbox_fetch,
        sandbox_clone,
        sandbox_worktree,
        sandbox_setup,
        sandbox_run,
        sandbox_output,
        sandbox_launch,
        sandbox_look,
        sandbox_http,
        sandbox_mcp,
        sandbox_stop,
        sandbox_clear,
    }
}

/// The scoped reads ([`agent_reads`]), in the same shape. Kept apart from [`tools`] until the
/// tool contract and the Ask/Plan gates list them (S8.22); [`agent_reads::schemas`] has their
/// input schemas and [`agent_reads::READ_ONLY_TOOLS`] their names.
pub fn read_tools() -> HashMap<&'static str, Run> {
    table! {
        sandbox_inventory,
        sandbox_inspect_service,
        sandbox_job_status,
        sandbox_events,
    }
}

/// The scoped actions ([`agent_actions`]): never in Ask or Plan, the Allow card first.
/// Kept apart from [`tools`] until the tool contract lists them (S8.22);
/// [`agent_actions::schemas`] has their input schemas.
pub fn action_tools() -> HashMap<&'static str, Run> {
    table! {
        sandbox_project_preview,
        sandbox_container_create,
        sandbox_service_action,
        sandbox_job_cancel,
    }
}

/// The Allow card's question (`policy.ask_to_run`).
pub fn card(what: &str, detail: &str) -> Value {
    json!([{
        "id": "sandbox_run",
        "prompt": format!("Run this in the chat's sandbox? {what}"),
        "detail": detail.chars().take(1500).collect::<String>(),
        "options": [
            {"id": "once", "label": "Allow once", "description": "Just this one. Ask again next time."},
            {"id": "sandbox", "label": "Allow sandbox commands in this chat",
             "description": "Commands and programs inside this chat's sandbox run without asking. Admin, system installs, releases and pushes stay refused."},
            {"id": "deny", "label": "Don't run", "description": "Nothing runs."},
        ],
    }])
}

/// What the card's answer means: "once", "sandbox" (remember it for the chat) or why not.
pub fn card_answer(out: &Value) -> String {
    if !out.is_object() {
        return NO_CARD.into();
    }
    if out.get("error").is_some_and(truthy) {
        return pystr(&out["error"]);
    }
    let picked: Vec<String> = out["answers"]["sandbox_run"]["selected"].as_array().into_iter().flatten().map(pystr).collect();
    if picked.iter().any(|p| p == "sandbox") {
        "sandbox".into()
    } else if picked.iter().any(|p| p == "once") {
        "once".into()
    } else {
        "The person chose not to run it.".into()
    }
}

/// A question card in `conv`'s chat, waited on: the answer as `ducky_ask_user` gives it.
async fn ask(api: &Arc<Api>, conv: &str, questions: Value, title: &str) -> Value {
    let cleaned = match normalize(&questions) {
        Ok(cleaned) => cleaned,
        Err(failed) => return json!({"ok": false, "error": failed}),
    };
    tokio::time::timeout(CARD_WAIT, ask_user(api, cleaned, title, conv)).await.unwrap_or_else(|_| json!({"ok": false, "error": NO_CARD}))
}

/// No card for this call: its chat allows sandbox commands (or everything). Only the chat
/// counts, never a workflow grant the identity carries.
pub async fn skips_card(who: &Value) -> bool {
    chat_allows_sandbox(&chat(who)).await
}

async fn chat_allows_sandbox(conv: &str) -> bool {
    if conv.is_empty() {
        return false;
    }
    let (kv, cid) = (Kv::open().await, conv.to_string());
    tokio::task::spawn_blocking(move || allows_sandbox(&kv, &cid)).await.unwrap_or(false)
}

/// `ask_to_run`: "once", "sandbox", or why not. No card when the chat already allows it.
pub async fn ask_to_run(api: &Arc<Api>, conv: &str, what: &str, detail: &str) -> String {
    if chat_allows_sandbox(conv).await {
        return "sandbox".into();
    }
    let answer = card_answer(&ask(api, conv, card(what, detail), "Sandbox").await);
    if answer == "sandbox" {
        let (kv, cid) = (Kv::open().await, conv.to_string());
        let _ = tokio::task::spawn_blocking(move || allow_sandbox(&kv, &cid)).await;
    }
    answer
}

/// `_approved`: '' when the person allowed it, else why not.
async fn approved(who: &Value, what: &str, detail: &str) -> String {
    let conv = chat(who);
    if conv.is_empty() {
        return NO_CHAT.into();
    }
    let Some(api) = crate::bridge::island_host::app() else { return NO_CARD.into() };
    let answer = ask_to_run(api, &conv, what, detail).await;
    if matches!(answer.as_str(), "once" | "sandbox") {
        String::new()
    } else {
        answer
    }
}

/// `_refused(command) or _approved(what, command)`.
async fn checked(who: &Value, what: &str, command: &str) -> String {
    let why = refusal(command);
    if why.is_empty() {
        approved(who, what, command).await
    } else {
        why.to_string()
    }
}

fn chat(who: &Value) -> String {
    who["conv_id"].as_str().map(str::trim).unwrap_or_default().to_string()
}

/// `_forward`: the call in this process, for the caller's chat.
async fn forward(who: &Value, call: &str, fields: Value) -> Value {
    let Some(api) = crate::bridge::island_host::app() else {
        return json!({"ok": false, "error": "Ducky's window didn't answer (this is not the app process). Is Ducky open?"});
    };
    let mut fields = fields.as_object().cloned().unwrap_or_default();
    if !fields.get("conv_id").is_some_and(truthy) {
        fields.insert("conv_id".into(), json!(chat(who)));
    }
    super::call(api, call, &fields).await
}

fn reply(args: &Value, out: &Value) -> Value {
    text(tool_json(out, arg_bool(args, "pretty")))
}

fn refused(args: &Value, why: String) -> Value {
    reply(args, &json!({"ok": false, "error": why}))
}

/// An argument as given, or `default` when it is missing (`null` too).
fn given(args: &Value, name: &str, default: Value) -> Value {
    args.get(name).filter(|v| !v.is_null()).cloned().unwrap_or(default)
}

fn list(args: &Value, name: &str) -> Vec<Value> {
    args.get(name).and_then(Value::as_array).cloned().unwrap_or_default()
}

fn object(args: &Value, name: &str) -> Value {
    Value::Object(args.get(name).and_then(Value::as_object).cloned().unwrap_or_default())
}

/// `" ".join([program, *map(str, args)])`.
fn joined(program: &str, rest: &[Value]) -> String {
    std::iter::once(program.to_string()).chain(rest.iter().map(pystr)).collect::<Vec<_>>().join(" ")
}

async fn sandbox_open(args: Value, who: Value) -> Value {
    reply(&args, &forward(&who, "open", json!({})).await)
}

async fn sandbox_fetch(args: Value, who: Value) -> Value {
    let (url, name) = (arg_str(&args, "url"), arg_str(&args, "name"));
    let why = approved(&who, &format!("Download {url}"), &format!("File: {}\nSaved in this chat's sandbox only.", if name.is_empty() { &url } else { &name })).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    reply(&args, &forward(&who, "fetch", json!({"url": url, "name": name, "sha256": arg_str(&args, "sha256")})).await)
}

async fn sandbox_clone(args: Value, who: Value) -> Value {
    let (repo, git_ref) = (arg_str(&args, "repo"), arg_str(&args, "ref"));
    let what = if git_ref.is_empty() { format!("Clone {repo}") } else { format!("Clone {repo} at {git_ref}") };
    let why = approved(&who, &what, "Into this chat's sandbox work folder.").await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    reply(&args, &forward(&who, "clone", json!({"repo": repo, "ref": git_ref, "name": arg_str(&args, "name")})).await)
}

async fn sandbox_worktree(args: Value, who: Value) -> Value {
    let repo_path = arg_str(&args, "repo_path");
    let commit = pystr(&given(&args, "commit", json!("HEAD")));
    let copy = list(&args, "copy");
    let mut detail = "Adds a git worktree (removed again when the sandbox is cleared). Your files don't change.".to_string();
    if !copy.is_empty() {
        detail.push_str(&format!("\nCopies: {}", copy.iter().map(pystr).collect::<Vec<_>>().join(", ")));
    }
    let why = approved(&who, &format!("Check out {commit} of {repo_path} into the sandbox"), &detail).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let fields = json!({"repo_path": repo_path, "commit": commit, "name": arg_str(&args, "name"), "copy": copy, "copy_from": arg_str(&args, "copy_from")});
    reply(&args, &forward(&who, "worktree", fields).await)
}

async fn sandbox_setup(args: Value, who: Value) -> Value {
    let runtime = arg_str(&args, "runtime");
    let why = approved(&who, &format!("Set up portable {runtime}"), "Downloaded once into Ducky's tools folder; nothing changes on the PC.").await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    reply(&args, &forward(&who, "setup", json!({"runtime": runtime})).await)
}

async fn sandbox_run(args: Value, who: Value) -> Value {
    let command = arg_str(&args, "command");
    let why = checked(&who, "Run a command", &command).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let background = arg_bool(&args, "background");
    let expect = given(&args, "expect_minutes", json!(0)).as_f64().unwrap_or(0.0).max(0.0);
    let fields = json!({
        "command": command, "shell": given(&args, "shell", json!("bash")), "timeout_s": given(&args, "timeout_s", json!(600.0)),
        "expect_minutes": expect, "background": background,
    });
    let out = forward(&who, "run", fields).await;
    reply(&args, &if background { out } else { early_return_hint(out) })
}

async fn sandbox_output(args: Value, who: Value) -> Value {
    let offset = given(&args, "offset", json!(0)).as_i64().unwrap_or(0);
    reply(&args, &forward(&who, "output", json!({"session_id": arg_str(&args, "session_id"), "offset": offset})).await)
}

async fn sandbox_launch(args: Value, who: Value) -> Value {
    let (program, rest) = (arg_str(&args, "program"), list(&args, "args"));
    let why = checked(&who, "Start a program", &joined(&program, &rest)).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let fields = json!({
        "program": program, "args": rest, "cwd": arg_str(&args, "cwd"), "name": arg_str(&args, "name"), "ports": list(&args, "ports"),
        "env": object(&args, "env"), "files": object(&args, "files"), "memory_mb": given(&args, "memory_mb", json!(4096)),
    });
    reply(&args, &forward(&who, "launch", fields).await)
}

async fn sandbox_look(args: Value, who: Value) -> Value {
    let fields = json!({
        "pid": given(&args, "pid", json!(0)), "capture_window": arg_bool(&args, "capture"), "hwnd": given(&args, "hwnd", json!(0)),
        "tail_chars": given(&args, "tail_chars", json!(4000)),
    });
    let out = forward(&who, "look", fields).await;
    let said = reply(&args, &out);
    let path = out["capture"]["path"].as_str().unwrap_or_default().to_string();
    if path.is_empty() {
        return said;
    }
    match tokio::task::spawn_blocking(move || super::capture::model_picture(std::path::Path::new(&path))).await {
        Ok(Some(picture)) => json!({"content": [said["content"][0].clone(), picture], "isError": false}),
        _ => said,
    }
}

async fn sandbox_http(args: Value, who: Value) -> Value {
    let fields = json!({
        "port": given(&args, "port", json!(0)), "method": given(&args, "method", json!("GET")), "path": given(&args, "path", json!("/")),
        "body": args.get("body").cloned().unwrap_or(Value::Null), "headers": object(&args, "headers"),
    });
    reply(&args, &forward(&who, "http", fields).await)
}

async fn sandbox_mcp(args: Value, who: Value) -> Value {
    let (command, rest) = (arg_str(&args, "command"), list(&args, "args"));
    if !command.is_empty() {
        let line = joined(&command, &rest);
        let why = checked(&who, "Start an MCP server", &line).await;
        if !why.is_empty() {
            return refused(&args, why);
        }
    }
    let fields = json!({
        "command": command, "args": rest, "url": arg_str(&args, "url"), "calls": list(&args, "calls"),
        "list_tools": arg_bool(&args, "list_tools"), "env": object(&args, "env"),
    });
    reply(&args, &forward(&who, "mcp", fields).await)
}

async fn sandbox_stop(args: Value, who: Value) -> Value {
    reply(&args, &forward(&who, "stop", json!({"pid": given(&args, "pid", json!(0))})).await)
}

async fn sandbox_clear(args: Value, who: Value) -> Value {
    reply(&args, &forward(&who, "clear", json!({})).await)
}

// The reads take scope from `who` only: a `conv_id` in the arguments is never looked at.
async fn sandbox_inventory(args: Value, who: Value) -> Value {
    let (kind, cursor) = (arg_str(&args, "kind"), arg_str(&args, "cursor"));
    reply(&args, &agent_reads::answer(&who, |feed, me| agent_reads::inventory(feed, me, &kind, &cursor)))
}

async fn sandbox_inspect_service(args: Value, who: Value) -> Value {
    let name = arg_str(&args, "name");
    reply(&args, &agent_reads::answer(&who, |feed, me| agent_reads::inspect_service(feed, me, &name)))
}

async fn sandbox_job_status(args: Value, who: Value) -> Value {
    let id = pystr(&given(&args, "id", json!("")));
    let ops = agent_actions::operations();
    reply(&args, &agent_reads::answer(&who, |feed, me| match (ops, id.trim().parse::<u64>()) {
        (Some(ops), Ok(number)) => agent_actions::status(&ops, me, number),
        _ => agent_reads::job_status(feed, me, &id),
    }))
}

async fn sandbox_project_preview(args: Value, who: Value) -> Value {
    let (service, image) = (arg_str(&args, "service"), arg_str(&args, "image"));
    let files: Vec<String> = list(&args, "files").iter().map(pystr).collect();
    let now = agent_reads::now_ms();
    reply(&args, &agent_reads::answer(&who, |feed, me| agent_actions::preview(feed, me, agent_actions::previews(), &service, &image, &files, now)))
}

async fn sandbox_container_create(args: Value, who: Value) -> Value {
    let revision = arg_str(&args, "revision");
    let now = agent_reads::now_ms();
    acted(&args, &who, |ops, feed, me| agent_actions::plan_create(ops, feed, me, agent_actions::previews(), &revision, now)).await
}

async fn sandbox_service_action(args: Value, who: Value) -> Value {
    let (name, action, revision) = (arg_str(&args, "name"), arg_str(&args, "action"), arg_str(&args, "revision"));
    let now = agent_reads::now_ms();
    acted(&args, &who, |ops, feed, me| agent_actions::plan_service_action(ops, feed, me, agent_actions::previews(), &name, &action, &revision, now)).await
}

async fn sandbox_job_cancel(args: Value, who: Value) -> Value {
    let id = given(&args, "id", json!(-1)).as_u64();
    let Some(me) = agent_reads::caller(&who) else { return reply(&args, &agent_reads::failed(agent_reads::NO_CHAT, "no_chat")) };
    let Some(ops) = agent_actions::operations() else { return reply(&args, &agent_actions::not_ready()) };
    let Some(id) = id else { return reply(&args, &agent_reads::failed("id must be a job_id number.", "bad_request")) };
    let out = tokio::task::spawn_blocking(move || agent_actions::cancel(&ops, &me, id)).await;
    reply(&args, &out.unwrap_or_else(|_| agent_reads::failed("The cancel stopped unexpectedly; sandbox_job_status shows the job.", "internal")))
}

/// A planned action: answered at once, or the Allow card (the sandbox's own rules) and then
/// the job through the tab's `Operations`.
async fn acted(args: &Value, who: &Value, plan: impl FnOnce(&Operations, &dyn agent_reads::Feed, &agent_reads::Caller) -> agent_actions::Planned) -> Value {
    let Some(me) = agent_reads::caller(who) else { return reply(args, &agent_reads::failed(agent_reads::NO_CHAT, "no_chat")) };
    let Some(ops) = agent_actions::operations() else { return reply(args, &agent_actions::not_ready()) };
    let planned = plan(&ops, agent_reads::feed().as_ref(), &me);
    let (request, what, detail) = match planned {
        agent_actions::Planned::Done(out) => return reply(args, &out),
        agent_actions::Planned::Ask { request, what, detail } => (request, what, detail),
    };
    let why = approved(who, &what, &detail).await;
    if !why.is_empty() {
        return refused(args, why);
    }
    let out = tokio::task::spawn_blocking(move || agent_actions::submit(ops, request, agent_actions::SUBMIT_WAIT)).await;
    reply(args, &out.unwrap_or_else(|_| agent_reads::failed("The action stopped unexpectedly; sandbox_job_status shows where it got to.", "internal")))
}

async fn sandbox_events(args: Value, who: Value) -> Value {
    let since = given(&args, "since", json!(0)).as_u64().unwrap_or(0);
    let name = arg_str(&args, "name");
    reply(&args, &agent_reads::answer(&who, |feed, me| agent_reads::events(feed, me, &name, since)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn every_sandbox_tool_is_in_the_contract() {
        for name in super::tools().keys() {
            assert!(crate::tools::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
        assert_eq!(super::tools().len(), 13);
    }

    #[test]
    fn the_cards_answer_reads_as_pythons() {
        let picked = |ids: &[&str]| json!({"ok": true, "answers": {"sandbox_run": {"selected": ids}}});
        assert_eq!(super::card_answer(&picked(&["sandbox"])), "sandbox");
        assert_eq!(super::card_answer(&picked(&["once"])), "once");
        assert_eq!(super::card_answer(&picked(&["deny"])), "The person chose not to run it.");
        assert_eq!(super::card_answer(&json!({"ok": false, "error": "Stopped by the person."})), "Stopped by the person.");
        assert_eq!(super::card_answer(&json!("x")), super::NO_CARD);
    }

    #[test]
    fn the_card_cuts_its_detail() {
        let card = super::card("Run a command", &"x".repeat(2000));
        assert_eq!(card[0]["detail"].as_str().map(str::len), Some(1500));
        assert_eq!(card[0]["prompt"], "Run this in the chat's sandbox? Run a command");
    }

    #[tokio::test]
    async fn a_workflow_grant_never_skips_the_sandbox_card() {
        use crate::workflows::grants::{hold, Grant};
        let held = hold(Grant { typed_command: "npm test".into(), ..Default::default() });
        assert!(!super::skips_card(&held.identity()).await);
        assert_eq!(super::approved(&held.identity(), "Run a command", "npm test").await, super::NO_CHAT);
    }

    #[test]
    fn the_read_tools_match_their_schemas_and_read_only_list() {
        let schemas = super::agent_reads::schemas();
        let mut names: Vec<&str> = super::read_tools().keys().copied().collect();
        names.sort();
        let mut listed = super::agent_reads::READ_ONLY_TOOLS.to_vec();
        listed.sort();
        assert_eq!(names, listed);
        for name in names {
            assert!(schemas.get(name).is_some(), "{name} has no schema");
            assert!(!super::tools().contains_key(name), "{name} must not need the Allow card");
        }
    }

    #[test]
    fn the_action_tools_match_their_schemas_and_stay_out_of_ask_and_plan() {
        let schemas = super::agent_actions::schemas();
        let mut names: Vec<&str> = super::action_tools().keys().copied().collect();
        names.sort();
        let mut listed = super::agent_actions::ACTION_TOOLS.to_vec();
        listed.sort();
        assert_eq!(names, listed);
        for name in names {
            assert!(schemas.get(name).is_some(), "{name} has no schema");
            assert!(!super::read_tools().contains_key(name), "{name} is not a read");
        }
    }

    #[tokio::test]
    async fn an_action_needs_a_chat_and_the_services_before_any_card() {
        let tools = super::action_tools();
        let said = |out: serde_json::Value| -> serde_json::Value { serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap() };
        for name in ["sandbox_container_create", "sandbox_service_action", "sandbox_job_cancel"] {
            let out = said(tools[name](json!({"conv_id": "someone-else", "name": "db", "action": "stop", "id": 1}), json!({})).await);
            assert_eq!(out["code"], "no_chat", "{name}");
            let out = said(tools[name](json!({"name": "db", "action": "stop", "id": 1}), json!({"conv_id": "chat-a"})).await);
            assert_eq!(out["code"], "not_ready", "{name}");
        }
    }

    #[tokio::test]
    async fn a_read_ignores_a_conv_id_in_its_arguments() {
        let tools = super::read_tools();
        let run = &tools["sandbox_inventory"];
        let said = run(json!({"conv_id": "someone-else"}), json!({})).await;
        let body: serde_json::Value = serde_json::from_str(said["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["code"], "no_chat");
        let said = run(json!({"conv_id": "someone-else", "kind": "service"}), json!({"conv_id": "chat-a"})).await;
        let body: serde_json::Value = serde_json::from_str(said["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!((body["ok"].clone(), body["kind"].clone()), (json!(true), json!("service")));
    }

    #[tokio::test]
    async fn a_call_without_a_chat_is_refused_before_any_card() {
        assert_eq!(super::approved(&json!({}), "Run a command", "echo").await, super::NO_CHAT);
        assert_eq!(super::checked(&json!({}), "Run a command", "git push").await, crate::sandbox::policy::refusal("git push"));
    }
}
