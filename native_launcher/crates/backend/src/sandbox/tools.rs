//! The `sandbox_*` agent tools (`backend/tools/core/sandbox_tools.py`): the refusals and the
//! Allow card first, in the calling agent's chat, then the work through [`super::call`].
//!
//! The card ([`ask_to_run`]) is the question store's (`agent/turn/questions.rs`), shown in
//! the chat as `ducky_ask_user` shows one; no card when the chat allows sandbox commands or
//! everything ([`skips_card`]). A workflow's grants never count here: Python's sandbox card
//! ignores them (only `ducky_terminal_run` honours them).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::policy::refusal;
use crate::agent::turn::questions;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::terminals::tools::early_return_hint;
use crate::tools::core::{arg_bool, arg_str, text, tool_json};
use crate::tools::panel::permission::{allow_sandbox, allows_sandbox, Kv};
use crate::tools::Run;

const NO_CHAT: &str = "A sandbox belongs to a chat, and this call has no chat.";
const NO_CARD: &str = "The approval card could not be shown.";
// ponytail: the card waits as long as `ducky_ask_user` would; Stop or the chat moving on ends it sooner.
const CARD_WAIT: Duration = Duration::from_secs(24 * 3600);

/// The agent tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), (|args, who| Box::pin($name(args, who))) as Run),)*])
        };
    }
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
    let store = match api.repos.store().await {
        Ok(store) => store,
        Err(failed) => return json!({"ok": false, "error": failed.0}),
    };
    let params = Map::from_iter([("questions".to_string(), questions), ("title".to_string(), json!(title)), ("conv_id".to_string(), json!(conv))]);
    let (_rid, event, mut answer) = match questions::ask(store, api.repos.data_dir(), params).await {
        Ok(asked) => asked,
        Err(failed) => return json!({"ok": false, "error": failed.0}),
    };
    api.publish(vec![event]);
    questions::wait(&mut answer, CARD_WAIT).await.unwrap_or_else(|| json!({"ok": false, "error": NO_CARD}))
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
        let held = hold(Grant { typed_command: "npm test".into(), run_chat: String::new() });
        assert!(!super::skips_card(&held.identity()).await);
        assert_eq!(super::approved(&held.identity(), "Run a command", "npm test").await, super::NO_CHAT);
    }

    #[tokio::test]
    async fn a_call_without_a_chat_is_refused_before_any_card() {
        assert_eq!(super::approved(&json!({}), "Run a command", "echo").await, super::NO_CHAT);
        assert_eq!(super::checked(&json!({}), "Run a command", "git push").await, crate::sandbox::policy::refusal("git push"));
    }
}
