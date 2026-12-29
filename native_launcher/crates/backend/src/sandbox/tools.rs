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
#[path = "agent_feed.rs"]
pub mod agent_feed;
pub use agent_feed::InventoryFeed;
// The skill's examples (sandbox_projects.md) checked against these tools' schemas (S8.48).
#[cfg(test)]
#[path = "projects_skill_tests.rs"]
mod projects_skill_tests;

use super::builds;
use super::inventory::{self, Inventory};
use super::vm::{cluster, kube_play, stacks};
use super::operations::Operations;
use super::policy::refusal;
use super::terms::{self, Terms};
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

/// The agent tools here, in `tools::table()`'s shape: the sandbox's own, the scoped reads,
/// the scoped actions and the meter and caps (`sandbox_stats` reads; `sandbox_limits` changes
/// caps, so it is an action: `toolsets::BLOCK_EXACT`).
pub fn tools() -> HashMap<&'static str, Run> {
    let mut all = own_tools();
    all.extend(read_tools());
    all.extend(action_tools());
    all.extend(table! {
        sandbox_stats,
        sandbox_limits,
        sandbox_image_build,
        sandbox_kube_apply,
        sandbox_kube_delete,
        sandbox_stack_up,
        sandbox_stack_down,
        sandbox_stack_logs,
        sandbox_volume_attach,
        sandbox_volume_detach,
        sandbox_k8s_start,
        sandbox_k8s,
        sandbox_k8s_load,
        sandbox_k8s_stop,
        sandbox_os,
        sandbox_disk,
        sandbox_copy_in,
        sandbox_publish,
        sandbox_debug,
        sandbox_image_search,
        sandbox_image_report,
        sandbox_stack_watch,
        sandbox_revisions,
        sandbox_models,
        sandbox_stack_job,
        sandbox_k8s_port,
        sandbox_template,
        sandbox_connections,
        sandbox_image_save,
    });
    all
}

/// The feature a tool is all of, for the features a version can leave out. `sandbox_os` is not
/// here: it stays, so a sandbox an earlier version set to Linux can go back with `os="pc"`.
fn feature_of(name: &str) -> Option<super::vm::Later> {
    use super::vm::Later;
    match name {
        "sandbox_stack_up" | "sandbox_stack_down" | "sandbox_stack_logs" => Some(Later::Stacks),
        "sandbox_kube_apply" | "sandbox_kube_delete" => Some(Later::KubeFiles),
        "sandbox_k8s_start" | "sandbox_k8s" | "sandbox_k8s_load" | "sandbox_k8s_stop" => Some(Later::Cluster),
        _ => None,
    }
}

/// Whether agents are offered `name` now: not while its feature is left out of this version
/// (`vm::not_in_this_version`, the same switch that refuses its call). A tool not offered stays
/// in [`tools`] and in the contract, so a call from an old prompt still answers the sentence.
/// Every tool is offered today.
pub fn offered(name: &str) -> bool {
    feature_of(name).and_then(super::vm::not_in_this_version).is_none()
}

fn own_tools() -> HashMap<&'static str, Run> {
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

/// The scoped reads ([`agent_reads`]): Ask and Plan may call them. [`agent_reads::schemas`]
/// has their input schemas and [`agent_reads::READ_ONLY_TOOLS`] their names.
pub fn read_tools() -> HashMap<&'static str, Run> {
    table! {
        sandbox_inventory,
        sandbox_inspect_service,
        sandbox_job_status,
        sandbox_events,
    }
}

/// The scoped actions ([`agent_actions`]): never in Ask or Plan, the Allow card first.
/// [`agent_actions::schemas`] has their input schemas.
pub fn action_tools() -> HashMap<&'static str, Run> {
    table! {
        sandbox_project_preview,
        sandbox_container_create,
        sandbox_service_action,
        sandbox_job_cancel,
    }
}

/// Written, not listed: none now (`sandbox_stats` and `sandbox_limits` moved into [`tools`]).
// ponytail: kept empty because `mcp::catalog`'s tests still name it; its owner drops it with the `live` flip.
pub fn planned_tools() -> HashMap<&'static str, Run> {
    HashMap::new()
}

/// What the scoped tools read: a feed a service connected, else the shared inventory; `None`
/// (no engine on this PC) answers the typed `unsupported` refusal.
fn scoped_feed() -> Option<Arc<dyn agent_reads::Feed>> {
    agent_reads::feed().or_else(|| inventory::shared().map(|inv| Arc::new(InventoryFeed(inv)) as Arc<dyn agent_reads::Feed>))
}

fn no_chat() -> Value {
    agent_reads::failed(agent_reads::NO_CHAT, "no_chat")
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

/// The person's yes to a publisher's terms, before a download that needs one: the sentence and
/// its link on a card only they can answer. "Allow everything" and the chat's other rules never
/// stand in for it. True: this card was answered with yes. False: agreed already, nothing was
/// asked. Err: why not. One card at a time, so two agents never ask the same thing twice.
pub async fn ask_terms(api: &Arc<Api>, conv: &str, terms: &'static Terms, what: &str) -> Result<bool, String> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    if terms.agreed().await {
        return Ok(false);
    }
    let out = ask(api, conv, terms.card(what), "Sandbox").await;
    if !terms::said_yes(&out) {
        return Err(if out.get("error").is_some_and(truthy) { pystr(&out["error"]) } else { terms.why() });
    }
    terms.agree().await.map(|()| true)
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

/// `out` with the chat's own stacks and containers named as its tools take them: `shop/web`, not
/// the compose project's `ducky-1a2b3c4d-shop/web`, and `mail`, not `ducky-<chat>-mail-1` (both
/// are taken).
fn own_names(chat: &str, out: Value) -> Value {
    own_names_with(chat, out, &|container| super::containers::plain_name(chat, container))
}

/// [`own_names`]; `given` is the name a container's saved record has.
fn own_names_with(chat: &str, out: Value, given: &dyn Fn(&str) -> Option<String>) -> Value {
    fn walk(value: &mut Value, front: &str, given: &dyn Fn(&str) -> Option<String>) {
        match value {
            Value::String(text) if text.contains(front) => *text = text.replace(front, ""),
            // A container's name alone, or first in a sentence about it.
            Value::String(text) if text.starts_with("ducky-") => {
                let end = text.find([':', ' ']).unwrap_or(text.len());
                if let Some(name) = given(&text[..end]) {
                    text.replace_range(..end, &name);
                }
            }
            Value::Array(all) => all.iter_mut().for_each(|v| walk(v, front, given)),
            Value::Object(all) => all.values_mut().for_each(|v| walk(v, front, given)),
            _ => {}
        }
    }
    let mut out = out;
    walk(&mut out, &stacks::project_name(chat, ""), given);
    out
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
    // The project says which template a new sandbox starts from (`templates::for_open`).
    let out = forward(&who, "open", json!({"project": who["project_root"].as_str().unwrap_or_default()})).await;
    let out = super::own_machine::with_choice(out, super::own_machine::chosen(&chat(&who)));
    reply(&args, &super::launchers::answer_with_open_ports(&chat(&who), out).await)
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
    let what = format!("Set up portable {runtime}");
    let conv = chat(&who);
    // The card with a publisher's terms names the download too, so its yes is the yes to both.
    let mut asked = false;
    if let (false, Some(api)) = (conv.is_empty(), crate::bridge::island_host::app()) {
        if let Some(terms) = super::setup_terms(&conv, &runtime).await {
            asked = match ask_terms(api, &conv, terms, &what).await {
                Ok(asked) => asked,
                Err(why) => return refused(&args, why),
            };
        }
    }
    if !asked {
        let why = approved(&who, &what, "Downloaded once into Ducky's tools folder; nothing changes on the PC.").await;
        if !why.is_empty() {
            return refused(&args, why);
        }
    }
    reply(&args, &forward(&who, "setup", json!({"runtime": runtime})).await)
}

/// What `sandbox_run` hands the dispatcher: every argument of its schema. `image` decides
/// where the command runs (`dispatch::run`): one left out here would run it on the PC instead.
fn run_fields(args: &Value) -> Value {
    let expect = given(args, "expect_minutes", json!(0)).as_f64().unwrap_or(0.0).max(0.0);
    json!({
        // No name stays no name: `run_shell` picks what runs behind these walls.
        "command": arg_str(args, "command"), "shell": arg_str(args, "shell"), "timeout_s": given(args, "timeout_s", json!(600.0)),
        "expect_minutes": expect, "background": arg_bool(args, "background"),
        "image": arg_str(args, "image"), "trace": arg_bool(args, "trace"),
        "may_wait": true,
    })
}

async fn sandbox_run(args: Value, who: Value) -> Value {
    let (command, image) = (arg_str(&args, "command"), arg_str(&args, "image"));
    let what = if image.trim().is_empty() { "Run a command".to_string() } else { format!("Run a command in the image {}", image.trim()) };
    let why = checked(&who, &what, &command).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let background = arg_bool(&args, "background");
    let out = forward(&who, "run", run_fields(&args)).await;
    reply(&args, &if background { out } else { early_return_hint(out) })
}

async fn sandbox_output(args: Value, who: Value) -> Value {
    let offset = given(&args, "offset", json!(0)).as_i64().unwrap_or(0);
    let fields = json!({"session_id": arg_str(&args, "session_id"), "offset": offset, "wait_for": arg_str(&args, "wait_for"), "timeout_s": given(&args, "timeout_s", json!(crate::terminals::wait::DEFAULT_S))});
    reply(&args, &forward(&who, "output", fields).await)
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
        "may_wait": true,
    });
    let out = forward(&who, "launch", fields).await;
    reply(&args, &super::launchers::answer_with_open_ports(&chat(&who), out).await)
}

async fn sandbox_look(args: Value, who: Value) -> Value {
    let fields = json!({
        "pid": given(&args, "pid", json!(0)), "capture_window": arg_bool(&args, "capture"), "hwnd": given(&args, "hwnd", json!(0)),
        "tail_chars": given(&args, "tail_chars", json!(4000)),
    });
    let out = forward(&who, "look", fields).await;
    let out = super::launchers::answer_with_open_ports(&chat(&who), out).await;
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
    let mut fields = json!({"pid": given(&args, "pid", json!(0))});
    let session_id = arg_str(&args, "session_id");
    if !session_id.is_empty() {
        fields["session_id"] = json!(session_id);
    }
    reply(&args, &forward(&who, "stop", fields).await)
}

async fn sandbox_clear(args: Value, who: Value) -> Value {
    reply(&args, &forward(&who, "clear", json!({})).await)
}

/// `chat`'s clusters, a stopped one too, for every clear and a chat's delete
/// (`teardown::chat`): what went, and why one stayed. Their claims are checked while the
/// sandbox folder is still there.
pub(crate) async fn clear_chat_clusters(chat: &str) -> (Vec<Value>, Vec<Value>) {
    let sandbox = super::paths::sandbox_dir(chat, false).unwrap_or_default();
    clear_clusters(chat, cluster::list(), |owner| stop_cluster(owner, sandbox.clone())).await
}

/// Removes each of `clusters` that is `chat`'s, running or stopped: what went, and why one
/// stayed (it holds claims: a person deletes those first).
async fn clear_clusters<F>(chat: &str, clusters: Vec<(String, super::vm::OwnerKey, bool)>, remove: impl Fn(super::vm::OwnerKey) -> F) -> (Vec<Value>, Vec<Value>)
where
    F: std::future::Future<Output = Value>,
{
    let (mut removed, mut kept) = (Vec::new(), Vec::new());
    for (name, owner, _) in clusters.into_iter().filter(|(_, owner, _)| !chat.is_empty() && owner.chat == chat) {
        let out = remove(owner).await;
        if out["ok"] == true {
            removed.push(json!(format!("cluster {name}")));
        } else {
            kept.push(json!(format!("cluster {name}: {}", out["error"].as_str().unwrap_or("it could not be removed"))));
        }
    }
    (removed, kept)
}

// The reads take scope from `who` only: a `conv_id` in the arguments is never looked at.
async fn sandbox_inventory(args: Value, who: Value) -> Value {
    let (kind, cursor) = (arg_str(&args, "kind"), arg_str(&args, "cursor"));
    fresh(shelves_of(&kind)).await;
    reply(&args, &agent_reads::answer(&who, scoped_feed(), |feed, me| agent_reads::inventory(feed, me, &kind, &cursor)))
}

async fn sandbox_inspect_service(args: Value, who: Value) -> Value {
    fresh(&["service"]).await;
    let asked = arg_str(&args, "name");
    let row = my_container(&who, &asked);
    let name = row.as_ref().map_or(asked, |row| row.name.clone());
    let mut out = agent_reads::answer(&who, scoped_feed(), |feed, me| agent_reads::inspect_service(feed, me, &name));
    if let Some(row) = row.filter(|_| out["ok"] == true) {
        let lines = tokio::task::spawn_blocking(move || super::vm::production_for(&row.owner_chat).map(|engine| agent_feed::last_lines(engine.as_ref(), &row.owner_chat, &row.name)).unwrap_or_default());
        out["log_excerpt"] = json!(agent_reads::excerpt(&lines.await.unwrap_or_default()));
    }
    reply(&args, &out)
}

/// The calling chat's container an agent names (`agent_feed::container`).
fn my_container(who: &Value, asked: &str) -> Option<inventory::Row> {
    let me = agent_reads::caller(who)?;
    agent_feed::container(&*inventory::shared()?, &me.chat, asked)
}

/// The engine listings a read of `kind` needs: stacks and networks are made from the services.
fn shelves_of(kind: &str) -> &'static [&'static str] {
    match kind.trim() {
        "" | "all" => &["service", "image", "cluster"],
        "image" => &["image"],
        "cluster" => &["cluster"],
        "volume" => &[],
        _ => &["service"],
    }
}

/// An agent's read sees the engine as it is without the tab open: a shelf never listed, or
/// stale (nothing lists it when no tab ticks), is listed once now. A sleeping engine isn't
/// probed (`Inventory::refresh`). No loop, no timer.
pub(crate) fn shelf_fresh(inv: &Inventory, kind: &str) {
    if inv.snapshot(kind).is_none_or(|s| s.stale) {
        inv.refresh(kind);
    }
}

pub(crate) fn services_fresh(inv: &Inventory) {
    shelf_fresh(inv, "service");
}

async fn fresh(kinds: &'static [&'static str]) {
    if let Some(inv) = inventory::shared().filter(|_| !kinds.is_empty()) {
        let _ = tokio::task::spawn_blocking(move || kinds.iter().for_each(|kind| shelf_fresh(&inv, kind))).await;
    }
}

/// A job id as a number or as its text; anything else is None.
fn job_number(id: &Value) -> Option<u64> {
    id.as_u64().or_else(|| id.as_str().and_then(|text| text.trim().parse().ok()))
}

async fn sandbox_job_status(args: Value, who: Value) -> Value {
    let id = pystr(&given(&args, "id", json!("")));
    let ops = agent_actions::operations();
    reply(&args, &agent_reads::answer(&who, scoped_feed(), |feed, me| match (ops, id.trim().parse::<u64>()) {
        (Some(ops), Ok(number)) => agent_actions::status(&ops, me, number),
        _ => agent_reads::job_status(feed, me, &id),
    }))
}

async fn sandbox_project_preview(args: Value, who: Value) -> Value {
    let (asked, image) = (arg_str(&args, "service"), arg_str(&args, "image"));
    fresh(&["service"]).await;
    // A service that exists is a rebuild, whichever of its names was given. A stack's service only
    // by its stack (`shop/web`): a bare `web` may be a new service next to it.
    let there = my_container(&who, &asked).filter(|row| super::part_of(row).is_none() || row.name == asked.trim() || asked.contains('/'));
    let service = there.map_or(asked, |row| row.name);
    let files: Vec<String> = list(&args, "files").iter().map(pystr).collect();
    // Said now, not after the Allow card of the create: these files hold nothing to build from.
    if let Some(Err(no)) = (!files.is_empty()).then(|| agent_actions::files_build(&service, &files)) {
        return reply(&args, &no);
    }
    let now = agent_reads::now_ms();
    reply(&args, &agent_reads::answer(&who, scoped_feed(), |feed, me| agent_actions::preview(feed, me, agent_actions::previews(), &service, &image, &files, now)))
}

async fn sandbox_container_create(args: Value, who: Value) -> Value {
    let revision = arg_str(&args, "revision");
    let now = agent_reads::now_ms();
    acted(&args, &who, |ops, feed, me| agent_actions::plan_create(ops, feed, me, agent_actions::previews(), &revision, now)).await
}

async fn sandbox_service_action(args: Value, who: Value) -> Value {
    let (asked, action, revision) = (arg_str(&args, "name"), arg_str(&args, "action"), arg_str(&args, "revision"));
    if crate::mcp::catalog::CONTAINER_ACTIONS.contains(&action.trim()) {
        return container_action(args, who, asked.trim(), action.trim()).await;
    }
    fresh(&["service"]).await;
    let row = my_container(&who, &asked);
    if let Some(out) = part_action(&args, &who, row.as_ref(), &action).await {
        return reply(&args, &out);
    }
    let name = row.map_or(asked, |row| row.name);
    let now = agent_reads::now_ms();
    acted(&args, &who, |ops, feed, me| agent_actions::plan_service_action(ops, feed, me, agent_actions::previews(), &name, &action, &revision, now)).await
}

/// Pause, resume, kill and rename: done at once by `container_life::agent` (no job), which finds
/// the container, or for the first three the whole stack, among this chat's own.
async fn container_action(args: Value, who: Value, name: &str, action: &str) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let (to, signal) = (arg_str(&args, "to").trim().to_string(), arg_str(&args, "signal").trim().to_string());
    if name.is_empty() || (action == "rename" && to.is_empty()) {
        return reply(&args, &agent_reads::failed("name is required, and for rename also to: the new name.", "bad_request"));
    }
    let detail = match action {
        "pause" => "It keeps its memory and answers nothing until it is resumed.".to_string(),
        "kill" => format!("Signal {}: a program that ends this way can't save first.", if signal.is_empty() { "KILL" } else { &signal }),
        "rename" => format!("To {to}"),
        _ => "It goes on where it was paused.".to_string(),
    };
    let why = approved(&who, &format!("{}{} {name}", action[..1].to_uppercase(), &action[1..]), &detail).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let out = super::container_life::agent(json!({"name": name, "action": action, "to": to, "signal": signal}), who).await;
    noted(&me.chat, name, super::events::Kind::Lifecycle, action, &out);
    reply(&args, &out)
}

/// Start, stop, restart or recover of a stack's service or a Kubernetes-file pod's container:
/// its own compose or pod command, as the tab's buttons run it (`super::part_action`). As a
/// lone container it was asked for by a name this chat never made ("no such container").
/// `None`: not such a part (or an action [`agent_actions`] answers), go on.
async fn part_action(args: &Value, who: &Value, row: Option<&inventory::Row>, action: &str) -> Option<Value> {
    let row = row.filter(|row| super::part_of(row).is_some())?.clone();
    // Compose and pods have no "recover": bringing the stopped one up again is their start.
    let action: &'static str = match action.trim() {
        "recover" | "start" => "start",
        "stop" => "stop",
        "restart" => "restart",
        _ => return None,
    };
    if args.get("conv_id").is_some() {
        return Some(agent_reads::failed("This tool acts on this chat only.", "untrusted_caller"));
    }
    let what = format!("{}{} {}", action[..1].to_uppercase(), &action[1..], row.name);
    let why = approved(who, &what, &row.name).await;
    if !why.is_empty() {
        return Some(json!({"ok": false, "error": why}));
    }
    let (name, chat) = (row.name.clone(), row.owner_chat.clone());
    let out = tokio::task::spawn_blocking(move || super::part_action(&row, action)).await;
    let mut out = out.unwrap_or_else(|_| agent_reads::failed("The action stopped unexpectedly.", "internal"));
    noted(&chat, &name, super::events::Kind::Lifecycle, action, &out);
    if out["ok"] == true {
        out["changed_resources"] = json!([name]);
    }
    Some(out)
}

/// What a tool did to `name`, on the chat's own timeline (`sandbox_events`): the engine's
/// events are about single containers, so a build, a stack or a cap change left no line.
/// A failure names its reason when its words do (a full disk, a port in use, an image it
/// can't pull, a stopped engine), so Diagnose gives that fix and not "read its logs".
fn noted(chat: &str, name: &str, kind: super::events::Kind, action: &str, out: &Value) {
    let ok = out["ok"] == true;
    let error = out["error"].as_str().unwrap_or("no reason given");
    let message = if ok { format!("{action} done") } else { format!("{action} failed: {}", error.chars().take(300).collect::<String>()) };
    let reason = if ok { None } else { super::events::reason_in(error) };
    let draft = super::events::Draft { service: name.into(), kind, action: action.into(), ok: Some(ok), reason, detail: json!({"message": message}), ..Default::default() };
    super::events::store().append(chat, chat, draft);
}

async fn sandbox_job_cancel(args: Value, who: Value) -> Value {
    // The same id forms `sandbox_job_status` takes: a number, or its text ("4").
    let id = job_number(&given(&args, "id", json!(-1)));
    let Some(me) = agent_reads::caller(&who) else { return reply(&args, &no_chat()) };
    let Some(ops) = agent_actions::operations() else { return reply(&args, &agent_actions::not_ready()) };
    let Some(id) = id else { return reply(&args, &agent_reads::failed("id must be a job_id number.", "bad_request")) };
    let out = tokio::task::spawn_blocking(move || agent_actions::cancel(&ops, &me, id)).await;
    reply(&args, &out.unwrap_or_else(|_| agent_reads::failed("The cancel stopped unexpectedly; sandbox_job_status shows the job.", "internal")))
}

/// A planned action: answered at once, or the Allow card (the sandbox's own rules) and then
/// the job through the tab's `Operations`.
async fn acted(args: &Value, who: &Value, plan: impl FnOnce(&Operations, &dyn agent_reads::Feed, &agent_reads::Caller) -> agent_actions::Planned) -> Value {
    let Some(me) = agent_reads::caller(who) else { return reply(args, &no_chat()) };
    let Some(ops) = agent_actions::operations() else { return reply(args, &agent_actions::not_ready()) };
    let Some(feed) = scoped_feed() else { return reply(args, &agent_reads::unsupported()) };
    let planned = plan(&ops, feed.as_ref(), &me);
    let (request, what, detail) = match planned {
        agent_actions::Planned::Done(out) => return reply(args, &out),
        agent_actions::Planned::Ask { request, what, detail } => (request, what, detail),
    };
    let why = approved(who, &what, &detail).await;
    if !why.is_empty() {
        return refused(args, why);
    }
    let request = match from_files(&me, request).await {
        Ok(request) => request,
        Err(out) => return reply(args, &out),
    };
    let out = tokio::task::spawn_blocking(move || agent_actions::submit(ops, request, agent_actions::SUBMIT_WAIT)).await;
    reply(args, &out.unwrap_or_else(|_| agent_reads::failed("The action stopped unexpectedly; sandbox_job_status shows where it got to.", "internal")))
}

/// A create or rebuild from the sandbox's files: the image is built first, exactly as
/// `sandbox_image_build` builds it, and the service is then made from that image. The job's own
/// build step needs a project folder these jobs don't carry, so it refused every time.
async fn from_files(me: &agent_reads::Caller, mut request: super::operations::Request) -> Result<super::operations::Request, Value> {
    let super::operations::Action::Run(spec) = &mut request.action else { return Ok(request) };
    let (verb, service, build) = match spec.args.as_slice() {
        [verb, service, flag, files @ ..] if flag == "--files" => (verb.clone(), service.clone(), agent_actions::files_build(service, files)?),
        _ => return Ok(request),
    };
    let (owner, asked) = (me.clone(), build);
    let out = finished(tokio::task::spawn_blocking(move || image_build_now(&owner, &asked)).await);
    noted(&me.chat, &service, super::events::Kind::Build, "build", &out);
    let Some(image) = out["image"].as_str().filter(|_| out["ok"] == true) else { return Err(out) };
    spec.args = vec![verb, service, "--image".into(), image.to_string()];
    Ok(request)
}

async fn sandbox_events(args: Value, who: Value) -> Value {
    let since = given(&args, "since", json!(0)).as_u64().unwrap_or(0);
    let name = arg_str(&args, "name");
    reply(&args, &agent_reads::answer(&who, scoped_feed(), |feed, me| agent_reads::events(feed, me, &name, since)))
}

use live_stats::sandbox_stats;

/// `sandbox_stats(seconds, range, pods, name)` (S8.25 + S8.33): read-only, for the calling
/// chat's own watched rows (the chat is the sandbox, never an argument).
mod live_stats {
    use serde_json::{json, Value};

    use super::super::vm::{cluster, kind, pod_stats};
    use super::super::{stats, stats_tool, watchdog};
    use super::{agent_reads, no_chat, own_names, reply, scoped_feed};

    /// This chat's watched rows as the meter's targets: its apps, handed-off pids, terminal
    /// commands, containers, stacks and clusters. Another chat's rows never reach the meter;
    /// a row two lists hold is measured once.
    pub fn my_targets(rows: Vec<watchdog::Watched>, chat: &str) -> Vec<stats::Target> {
        let mut seen = std::collections::HashSet::new();
        rows.into_iter().filter(|w| w.target.sandbox == chat && seen.insert(w.target.name.clone())).map(|w| w.target).collect()
    }

    /// One of this chat's clusters by name or id; another chat's reads as missing.
    fn my_cluster(feed: &dyn agent_reads::Feed, me: &agent_reads::Caller, name: &str) -> Result<agent_reads::Resource, Value> {
        let name = name.trim();
        feed.resources()
            .into_iter()
            .find(|r| r.kind == "cluster" && r.owner_chat == me.chat && (r.project.is_empty() || r.project == me.project) && (r.name == name || r.id == name))
            .ok_or_else(|| agent_reads::failed(&format!("No cluster {name:?} in this chat's sandbox."), "not_found"))
    }

    /// `sandbox_stats(seconds, range, pods, name)` for one chat. `pods` is asked only for a
    /// running cluster of this chat's; a stopped one answers its state and no pods.
    pub fn stats_answer(
        meter: &stats::Meter,
        src: &dyn stats::Source,
        feed: &dyn agent_reads::Feed,
        me: &agent_reads::Caller,
        targets: &[stats::Target],
        args: &Value,
        pods: &dyn Fn(&str) -> Result<Vec<pod_stats::Pod>, String>,
        wait: stats_tool::Wait,
    ) -> Value {
        let range = match args.get("range").and_then(Value::as_str).map(str::trim) {
            None | Some("") => None,
            Some(word) => match stats::Range::parse(word) {
                Some(range) => Some(range),
                None => return json!({"ok": false, "code": "bad_request", "error": "range is 10m, 1h or 24h"}),
            },
        };
        let cluster = if args.get("pods").and_then(Value::as_bool) == Some(true) {
            let c = match my_cluster(feed, me, args["name"].as_str().unwrap_or("")) {
                Ok(c) => c,
                Err(refused) => return refused,
            };
            let listed = if c.state == "running" { pods(&c.name) } else { Ok(Vec::new()) };
            Some(match listed {
                Ok(list) => json!({"name": c.name, "state": c.state, "pods": list}),
                Err(why) => json!({"name": c.name, "state": c.state, "pods": [], "error": agent_reads::clean(&why)}),
            })
        } else {
            None
        };
        let seconds = args["seconds"].as_u64().unwrap_or(0).min(stats_tool::MAX_SECONDS);
        let ask = stats_tool::Ask { sandbox: &me.chat, targets, budget: None, caps: Value::Null, range };
        let mut out = stats_tool::sandbox_stats(meter, src, &ask, seconds, wait);
        if let Some(c) = cluster {
            out["cluster"] = c;
        }
        out
    }

    pub async fn sandbox_stats(args: Value, who: Value) -> Value {
        let Some(me) = agent_reads::caller(&who) else { return reply(&args, &no_chat()) };
        let Some(feed) = scoped_feed() else { return reply(&args, &agent_reads::unsupported()) };
        // kubectl only for a running cluster of this chat's: its tools are installed (the
        // cluster needed them), so `ensure_tools` finds them and downloads nothing.
        let mut tools = None;
        if args.get("pods").and_then(Value::as_bool) == Some(true) {
            if let Ok(c) = my_cluster(feed.as_ref(), &me, args["name"].as_str().unwrap_or("")) {
                if c.state == "running" {
                    tools = kind::ensure_tools().await.ok().map(|t| (t.kubectl, cluster::MACHINE.kubeconfig(&c.name)));
                }
            }
        }
        let asked = args.clone();
        let out = tokio::task::spawn_blocking(move || {
            let pods = |name: &str| match &tools {
                Some((kubectl, kubeconfig)) => pod_stats::pods(kubectl, kubeconfig, name).map_err(|e| e.to_string()),
                None => Err("kubectl isn't set up for this cluster".to_string()),
            };
            let mut rows = watchdog::rows_now();
            // The chat's containers from the inventory cache too, for a host that lists none.
            rows.extend(super::super::inventory::watched());
            let targets = my_targets(rows, &me.chat);
            let mut wait = stats_tool::real_wait;
            own_names(&me.chat, stats_answer(stats::meter(), &stats::Live, feed.as_ref(), &me, &targets, &asked, &pods, &mut wait))
        })
        .await;
        let out = out.unwrap_or_else(|_| agent_reads::failed("Measuring stopped unexpectedly.", "internal"));
        reply(&args, &out)
    }

    #[cfg(test)]
    mod tests {
        use std::cell::Cell;
        use std::time::Instant;

        use serde_json::json;

        use super::super::super::stats::tests::{p, set, Fake};
        use super::super::super::stats::{Measure, Meter, Target, MINUTE};
        use super::super::agent_reads::{Caller, Event, Feed, Job, Resource};
        use super::*;

        struct Clusters(Vec<Resource>);
        impl Feed for Clusters {
            fn resources(&self) -> Vec<Resource> {
                self.0.clone()
            }
            fn jobs(&self) -> Vec<Job> {
                Vec::new()
            }
            fn events(&self) -> Vec<Event> {
                Vec::new()
            }
        }

        fn cluster(name: &str, chat: &str, state: &str) -> Resource {
            Resource { id: name.into(), kind: "cluster".into(), name: name.into(), owner_chat: chat.into(), state: state.into(), ..Default::default() }
        }

        fn me() -> Caller {
            Caller { chat: "chat-a".into(), project: "P".into() }
        }

        fn pod(name: &str) -> pod_stats::Pod {
            pod_stats::Pod { namespace: "default".into(), name: name.into(), cpu_percent: 12.5, memory_mb: 300 }
        }

        #[test]
        fn only_my_watched_rows_are_measured() {
            use super::super::super::watchdog::{Kind, Watched};
            let row = |name: &str, chat: &str| Watched {
                target: Target { name: name.into(), kind: "app".into(), sandbox: chat.into(), measure: Measure::Tree(10), limit_mb: None },
                kind: Kind::App,
                cpus: None,
                held_by_os: false,
            };
            let mine = my_targets(vec![row("chat-a/api", "chat-a"), row("chat-b/db", "chat-b"), row("chat-a/api", "chat-a")], "chat-a");
            assert_eq!(mine.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["chat-a/api"], "once, though the watchdog and the inventory both hold it");
            // Split so this line isn't the match: the live read takes the watchdog's own rows.
            assert!(include_str!("tools.rs").contains(concat!("let mut rows = watchdog::", "rows_now();")), "terminal commands included");
        }

        #[test]
        fn stats_over_an_hour_answers_average_and_peak() {
            let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
            let targets = [Target { name: "shop/api".into(), kind: "app".into(), sandbox: "chat-a".into(), measure: Measure::Tree(10), limit_mb: None }];
            for (i, mb) in [600u64, 2100, 600, 600].into_iter().enumerate() {
                set(&fake, &[p(10, 1, "node", mb, 0.0)]);
                meter.snapshot(&fake, &targets, None, false, t0 + MINUTE * i as u32);
            }
            let now = t0 + MINUTE * 3;
            let none = |_: &str| -> Result<Vec<pod_stats::Pod>, String> { panic!("no pods asked") };
            let out = stats_answer(&meter, &fake, &Clusters(Vec::new()), &me(), &targets, &json!({"name": "shop", "range": "1h"}), &none, &mut |_| now);
            assert_eq!(out["over"]["rows"]["shop/api"]["peak_mb"], 2100);
            assert_eq!(out["over"]["rows"]["shop/api"]["memory_mb"], 975);
            assert_eq!(out["over"]["rows"]["shop/api"]["range"], "1h");
            let bad = stats_answer(&meter, &fake, &Clusters(Vec::new()), &me(), &targets, &json!({"range": "1w"}), &none, &mut |_| now);
            assert_eq!((bad["ok"].clone(), bad["code"].clone()), (json!(false), json!("bad_request")));
        }

        #[test]
        fn pods_are_listed_for_my_cluster_only() {
            let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
            // The other chat's cluster has an id the asker never names.
            let mut theirs = cluster("shop-2", "chat-b", "paused");
            theirs.id = "cluster-id-7f3".into();
            let feed = Clusters(vec![cluster("ducky-chat-a-1", "chat-a", "running"), theirs]);
            let asked = Cell::new(0);
            let pods = |name: &str| {
                asked.set(asked.get() + 1);
                assert_eq!(name, "ducky-chat-a-1");
                Ok(vec![pod("api-7d9"), pod("db-0")])
            };
            let out = stats_answer(&meter, &fake, &feed, &me(), &[], &json!({"pods": true, "name": "ducky-chat-a-1"}), &pods, &mut |_| t0);
            assert_eq!(out["cluster"]["pods"].as_array().unwrap().len(), 2, "{out}");
            assert_eq!(out["cluster"]["pods"][0]["name"], "api-7d9");
            // By name or by id, another chat's cluster reads as missing: only the asked word comes back.
            for (word, unsaid) in [("shop-2", "cluster-id-7f3"), ("cluster-id-7f3", "shop-2")] {
                let theirs = stats_answer(&meter, &fake, &feed, &me(), &[], &json!({"pods": true, "name": word}), &pods, &mut |_| t0);
                assert_eq!(theirs["code"], "not_found", "{theirs}");
                assert!(theirs.get("cluster").is_none(), "{theirs}");
                for leak in ["chat-b", "paused", unsaid] {
                    assert!(!theirs.to_string().contains(leak), "{leak}: {theirs}");
                }
            }
            assert_eq!(asked.get(), 1, "another chat's cluster is never asked");
        }

        #[test]
        fn a_stopped_cluster_lists_no_pods_and_starts_nothing() {
            let (fake, meter, t0) = (Fake::default(), Meter::default(), Instant::now());
            let feed = Clusters(vec![cluster("ducky-chat-a-1", "chat-a", "stopped")]);
            let asked = Cell::new(0);
            let pods = |_: &str| {
                asked.set(asked.get() + 1);
                Ok(Vec::new())
            };
            let out = stats_answer(&meter, &fake, &feed, &me(), &[], &json!({"pods": true, "name": "ducky-chat-a-1"}), &pods, &mut |_| t0);
            assert_eq!(out["cluster"]["state"], "stopped");
            assert_eq!(out["cluster"]["pods"], json!([]));
            assert_eq!(asked.get(), 0, "nothing asked of a stopped cluster");
            assert_eq!(fake.podman_calls.get(), 0, "the machine isn't woken");
        }
    }
}

/// The refusal when a cap this call sets takes its row's project over the budget the person gave
/// that project; `force` never helps there. None: a read, or it fits (`refuses` answers).
fn over_project_budget(chat: &str, args: &Value, refuses: impl FnOnce(&str, &str, u64, f64) -> Option<Value>) -> Option<Value> {
    let cap = |key: &str| args.get(key).and_then(Value::as_f64).filter(|n| *n > 0.0).unwrap_or(0.0);
    let (memory_mb, cpus) = (cap("memory_mb"), cap("cpus"));
    // A spoofed `conv_id` is refused by the tool itself.
    if (memory_mb == 0.0 && cpus == 0.0) || args.get("conv_id").is_some() {
        return None;
    }
    refuses(chat, arg_str(args, "name").trim(), memory_mb as u64, cpus)
}

/// `sandbox_limits(name, memory_mb, cpus, force)`: reads and changes caps, so an action (never
/// in Ask or Plan). The chat's own production host ([`super::resource_control::limits_host`]),
/// the budgets and caps level now; a `conv_id` argument is `untrusted_caller`. Blocks.
async fn sandbox_limits(args: Value, who: Value) -> Value {
    use super::resource_control as rc;
    let Some(me) = agent_reads::caller(&who) else { return reply(&args, &no_chat()) };
    let mut asked = args.clone();
    let out = tokio::task::spawn_blocking(move || {
        // `shop/web`, as the other tools name a stack's service.
        if let Some(row) = asked["name"].as_str().filter(|name| !name.is_empty()).map(|name| rc::row_named(&me.chat, name)) {
            asked["name"] = json!(row);
        }
        let out = over_project_budget(&me.chat, &asked, rc::project_refuses)
            .unwrap_or_else(|| super::vm::limits::sandbox_limits(&rc::limits_host(&me.chat), rc::budgets(), rc::caps_level(), &asked));
        // A read leaves no line; a change (or one refused) does.
        if ["memory_mb", "cpus"].iter().any(|cap| asked.get(*cap).is_some_and(|v| !v.is_null())) {
            noted(&me.chat, &arg_str(&asked, "name"), super::events::Kind::Limit, "limits", &out);
            crate::api::usage_events::sandbox_limits_set("row", "agent", &out);
        }
        own_names(&me.chat, out)
    })
    .await;
    reply(&args, &out.unwrap_or_else(|_| agent_reads::failed("Changing caps stopped unexpectedly.", "internal")))
}

// ── image builds and Kubernetes files (S7.x): changes, so the Allow card first ──────────

/// The chat from the trusted caller only: a `conv_id` argument is `untrusted_caller`.
fn changer(args: &Value, who: &Value) -> Result<agent_reads::Caller, Value> {
    if args.get("conv_id").is_some() {
        return Err(agent_reads::failed("This tool acts on this chat only.", "untrusted_caller"));
    }
    agent_reads::caller(who).ok_or_else(no_chat)
}

fn disconnected() -> Value {
    agent_reads::failed(builds::NO_VM, "disconnected")
}

/// The refusal for a feature this version leaves out (`vm::refusal_here`), answered
/// right after the caller check (a spoofed `conv_id` is still `untrusted_caller`) and before
/// a folder is read, a card is shown or anything of Podman runs. `None`: go on.
fn later(args: &Value, what: super::vm::Later) -> Option<Value> {
    super::vm::refusal_here(what).map(|why| reply(args, &json!({"ok": false, "error": why})))
}

/// A base image never carries credentials (`user:token@registry/...`); a private base pulls
/// with the grant the engine holds.
// ponytail: no S7.18 base-image policy on main yet; call it here when it lands.
pub(crate) fn bases_ok(bases: &[String]) -> Result<(), String> {
    match bases.iter().find(|b| b.split_once('@').is_some_and(|(before, _)| !before.contains('/') && before.contains(':'))) {
        Some(_) => Err("A base image can't carry credentials; connect the registry on the Sandbox tab's Images page.".into()),
        None => Ok(()),
    }
}

/// A blocking tool's answer: its value (with `ok`), its refusal, or that it stopped.
fn finished(out: Result<Result<Value, String>, tokio::task::JoinError>) -> Value {
    match out {
        Ok(Ok(mut v)) => {
            if v.get("ok").is_none() {
                v["ok"] = json!(true);
            }
            v
        }
        Ok(Err(why)) => json!({"ok": false, "error": why}),
        Err(_) => agent_reads::failed("The tool stopped unexpectedly.", "internal"),
    }
}

/// A start whose job already ended failed is not ok: the caller reads why at once (`error` is
/// the job's own detail), never a start that looks fine and a cluster that never comes. A
/// fallback that succeeded keeps the answer ok.
fn failed_job_is_not_ok(mut answer: Value) -> Value {
    if answer["job"]["state"] == "failed" && answer["fallback"]["state"] != "succeeded" {
        let why = answer["job"]["detail"].as_str().filter(|detail| !detail.is_empty()).unwrap_or("the job failed").to_string();
        answer["ok"] = json!(false);
        answer["error"] = json!(why);
    }
    answer
}

const SECRET_NAMES_ONLY: &str = "secrets takes the names of secrets saved on the Sandbox tab's Builds page, like [\"npm\"], never a value.";

/// The build arguments that name something saved: a value or a login in one is refused before
/// the card, and never repeated in the answer (it would land in the chat a second time).
fn build_names_ok(args: &Value) -> Result<(), String> {
    let here = |key: &str| args.get(key).filter(|v| !v.is_null());
    let name_ok = |v: &Value| v.as_str().is_some_and(|s| (1..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)));
    if here("secrets").is_some_and(|v| !v.as_array().is_some_and(|names| names.iter().all(name_ok))) {
        return Err(SECRET_NAMES_ONLY.into());
    }
    if here("ssh").is_some_and(|v| !v.is_boolean()) {
        return Err("ssh is true or false: the key itself is saved on the Sandbox tab's Builds page.".into());
    }
    if here("cache_repo").is_some_and(|v| !v.as_str().is_some_and(|repo| !repo.contains(['@', ' ']) && !repo.contains("://"))) {
        return Err("cache_repo is a registry repository like ghcr.io/me/cache, with no login in it.".into());
    }
    if here("platforms").is_some_and(|v| !v.as_array().is_some_and(|all| all.iter().all(Value::is_string))) {
        return Err("platforms is a list like [\"linux/amd64\", \"linux/arm64\"].".into());
    }
    Ok(())
}

/// The Allow card's detail for a build: its tag, and the saved secrets and key it may read.
fn build_detail(args: &Value, tag: &str) -> String {
    let secrets = list(args, "secrets").iter().map(pystr).collect::<Vec<_>>().join(", ");
    let mut detail = format!("tag {tag}");
    if !secrets.is_empty() {
        detail.push_str(&format!("\nReads the saved secrets: {secrets}"));
    }
    if arg_bool(args, "ssh") {
        detail.push_str("\nUses the saved SSH key");
    }
    detail
}

/// `sandbox_image_build(context, tag, dockerfile, timeout_s, no_cache, secrets, ssh, cache_repo,
/// platforms)`: builds inside Ducky's
/// VM, recorded in the chat's build history (`builds::image_build`). The context is checked
/// (`builds::parse`) before the card; links out of the sandbox are refused inside the build.
async fn sandbox_image_build(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    if let Err(why) = build_names_ok(&args) {
        return refused(&args, why);
    }
    let sandbox = match super::paths::sandbox_dir(&me.chat, false) {
        Ok(dir) => dir,
        Err(why) => return refused(&args, why),
    };
    let req = match builds::parse(&args, &sandbox, &me.chat) {
        Ok(req) => req,
        Err(why) => return refused(&args, why),
    };
    if super::vm::production_for(&me.chat).is_none() {
        return reply(&args, &disconnected());
    }
    let why = approved(&who, &builds::allow_card(&arg_str(&args, "context")), &build_detail(&args, &req.tag)).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let (asked, chat, tag) = (args.clone(), me.chat.clone(), req.tag.clone());
    let out = finished(tokio::task::spawn_blocking(move || image_build_now(&me, &asked)).await);
    noted(&chat, &tag, super::events::Kind::Build, "build", &out);
    reply(&args, &with_cluster_image(out))
}

/// The build itself, for `me` (`args`: `sandbox_image_build`'s own). Blocking.
fn image_build_now(me: &agent_reads::Caller, args: &Value) -> Result<Value, String> {
    let engine = super::vm::production_for(&me.chat);
    // The context and Containerfile are read by Podman's client, which packs and sends them.
    let to_box = |p: &std::path::Path| super::vm::paths::client_path(&p.to_string_lossy());
    let owner = agent_actions::owner(me);
    // Permitted, then pulled when missing: the build itself never pulls (`--pull=never`).
    let bases = |bases: &[String]| {
        bases_ok(bases)?;
        // The pull asks the engine's own Podman: wake it first, as a run does.
        if let Some(engine) = engine.as_deref() {
            engine.wake().map_err(|error| error.to_string())?;
        }
        builds::fetch_bases(super::registry::shared(), &owner, bases, &builds::history(&me.chat))
    };
    let built = builds::image_build(engine.as_deref(), &owner, &me.chat, args, &to_box, &bases);
    // The new image is listed with this chat at once, as after a run (`image_ran_by`).
    if let Some(image) = built.as_ref().ok().and_then(|answer| answer["image"].as_str()) {
        super::inventory::image_ran_by(image, &me.chat);
    }
    built
}

/// A built image's answer names it as a cluster holds it once loaded (`cluster::cluster_image`).
fn with_cluster_image(mut out: Value) -> Value {
    if let Some(image) = out["image"].as_str().filter(|_| out["ok"] == true) {
        out["cluster_image"] = json!(cluster::cluster_image(image));
    }
    out
}

/// Why a Kubernetes file may not start under the project's network rule (its pods would not
/// pass the project's gate). Taking one down is always allowed and never asks for the rule.
fn kube_network_refusal(apply: bool, project: &str, network: impl FnOnce() -> super::net_rules::BuildNetwork) -> Option<String> {
    apply.then(network).and_then(|network| super::vm::kind::network_refusal(&network, project, None))
}

/// `sandbox_kube_apply(file)` / `sandbox_kube_delete(file)` (`kube_play::TOOLS`): the file is
/// checked by kube_play (inside the sandbox, `check_kube`) on the chat's own network.
async fn kube(args: Value, who: Value, apply: bool) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    if let Some(no) = later(&args, super::vm::Later::KubeFiles) {
        return no;
    }
    let sandbox = match super::paths::sandbox_dir(&me.chat, false) {
        Ok(dir) => dir,
        Err(why) => return refused(&args, why),
    };
    if super::vm::production_for(&me.chat).is_none() {
        return reply(&args, &disconnected());
    }
    // Before the card: nobody is asked to allow what the rule refuses. Reading the rule may
    // start the project's gate, so it runs off the async threads.
    let (chat, project) = (me.chat.clone(), me.project.clone());
    let ruled = tokio::task::spawn_blocking(move || kube_network_refusal(apply, &project, || super::net_rules::for_build(&chat, &project))).await;
    if let Some(why) = ruled.unwrap_or_else(|_| Some("The project's network rule could not be read; nothing ran.".into())) {
        return refused(&args, why);
    }
    let file = arg_str(&args, "file");
    let what = if apply { format!("Run the Kubernetes file {file}") } else { format!("Stop what the Kubernetes file {file} started") };
    let why = approved(&who, &what, &file).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let (chat, played) = (me.chat.clone(), file.clone());
    let out = tokio::task::spawn_blocking(move || {
        let engine = super::vm::production_for(&me.chat).ok_or_else(|| builds::NO_VM.to_string())?;
        // Again: the person may have set a rule while the card waited.
        if let Some(why) = kube_network_refusal(apply, &me.project, || super::net_rules::for_build(&me.chat, &me.project)) {
            return Err(why);
        }
        let (owner, runtime) = (agent_actions::owner(&me), kube_play::runtime_dir());
        let done = if apply {
            // The look into the store asks the engine's own Podman: awake first, as for a run.
            engine.wake().map_err(|error| error.to_string())?;
            let images = StackImages { owner: owner.clone(), chat: me.chat.clone() };
            let ready = |image: &str| images.ready(image).map(Some);
            kube_play::sandbox_kube_apply(&*engine, &owner, &sandbox, &runtime, &file, &ready, &kube_play::port_answers)
        } else {
            kube_play::sandbox_kube_delete(&*engine, &owner, &sandbox, &runtime, &file)
        };
        // The tab's rows show the pods that came or went now, not on the next tick.
        super::inventory::services_changed();
        done
    })
    .await;
    let out = finished(out);
    noted(&chat, &played, super::events::Kind::Lifecycle, if apply { "apply" } else { "delete" }, &out);
    reply(&args, &out)
}

async fn sandbox_kube_apply(args: Value, who: Value) -> Value {
    kube(args, who, true).await
}

async fn sandbox_kube_delete(args: Value, who: Value) -> Value {
    kube(args, who, false).await
}

// ── compose stacks (`vm::stacks`): up and down are changes, logs a read ──────────────────────

/// One stack call for the trusted caller: the production store, the chat's live runner and
/// the containers' volumes (`containers::with_live`). A missing VM, runner or engine answers
/// `disconnected` with its sentence. `download`: this call may fetch docker-compose first
/// (only `sandbox_stack_up`). Blocks: call from `spawn_blocking`.
/// A stack's images through the registry port `sandbox_run` and image builds use: the same
/// names (`containers::run_name`: this chat's own builds stay local, another chat's are
/// refused), grants and pulls. The engine's own Podman answers whether one is there, so it
/// is woken first, as a run does.
struct StackImages {
    owner: super::vm::OwnerKey,
    chat: String,
}

impl StackImages {
    /// `image` in the VM's store by the rules of a single run, listed as this chat's; its full name.
    fn ready(&self, image: &str) -> Result<String, String> {
        use super::vm::run_image::{image_ok, ready_image, RULES};
        image_ok(image)?;
        let full = super::containers::run_name(&self.owner, image, &builds::history(&self.chat))?;
        ready_image(super::registry::shared(), &RULES, &self.owner, &self.owner.sandbox, &full, builds::BASE_PULL_TIMEOUT).map_err(|why| format!("{image} can't be used: {why}"))?;
        super::inventory::image_ran_by(&full, &self.chat);
        Ok(full)
    }

    /// Each image as a run names it, resolved; `pull` pulls the ones not there. The missing ones.
    fn each(&self, images: &[String], pull: bool) -> Result<Vec<String>, String> {
        use super::vm::run_image::{image_ok, unresolved_message, Resolver, RULES};
        if let Some(engine) = super::vm::production_for(&self.chat) {
            engine.wake().map_err(|error| error.to_string())?;
        }
        let (resolver, hist) = (super::registry::shared(), builds::history(&self.chat));
        let mut missing = Vec::new();
        for image in images {
            image_ok(image)?;
            let full = super::containers::run_name(&self.owner, image, &hist)?;
            // The project's rules, as for a run: allowed images, and a registry it may reach.
            let there = resolver.in_store(&self.owner, &full);
            if pull {
                self.ready(image)?;
            } else {
                (RULES.listed)(&self.chat, &full)?;
                let registry = super::registry::Reference::parse(&full);
                if !there && !registry.is_local() {
                    (RULES.may_reach)(&self.chat, &self.owner.sandbox, &registry.registry)?;
                }
                let resolved = resolver.resolve(&self.owner, &full).map_err(|why| unresolved_message(image, &why))?;
                (RULES.allowed)(&self.chat, &full, &resolved.id)?;
            }
            if !there {
                missing.push(image.clone());
            }
        }
        Ok(missing)
    }
}

impl stacks::Images for StackImages {
    fn missing(&self, images: &[String]) -> Result<Vec<String>, String> {
        self.each(images, false)
    }
    fn pull(&self, images: &[String]) -> Result<(), String> {
        self.each(images, true).map(|_| ())
    }
}

pub(crate) fn stack_call(me: &agent_reads::Caller, sandbox: &std::path::Path, download: bool, f: impl FnOnce(&stacks::Ctx) -> Value) -> Value {
    stack_call_with(me, sandbox, download, |ctx, _| f(ctx))
}

/// [`stack_call`], with the saved containers' context too (a volume attach recreates either).
fn stack_call_with(me: &agent_reads::Caller, sandbox: &std::path::Path, download: bool, f: impl FnOnce(&stacks::Ctx, &super::containers::Ctx) -> Value) -> Value {
    let down = |why: String| agent_reads::failed(&why, "disconnected");
    let store = match stacks::production() {
        Ok(store) => store,
        Err(why) => return down(why),
    };
    let runner = match if download { stacks::live_runner_downloading(&me.chat) } else { stacks::live_runner(&me.chat) } {
        Ok(runner) => runner,
        Err(why) => return down(why),
    };
    let Some(feed) = scoped_feed() else { return agent_reads::unsupported() };
    // A check pins its revision to the chat's containers and the apply compares them, both by the
    // list of now: pinned to an older one, the next refresh made the apply answer `preview_stale`
    // though nobody had changed anything (a slow Mac, right after the stack's first start).
    if let Some(inv) = inventory::shared().filter(|_| download) {
        services_fresh(&inv);
    }
    let cap_mb = super::resource_control::budgets().containers.memory_mb;
    let images = StackImages { owner: agent_actions::owner(me), chat: me.chat.clone() };
    let out = super::containers::with_live(&me.chat, &me.project, sandbox, |live| {
        let ctx = stacks::Ctx {
            me,
            sandbox,
            feed: feed.as_ref(),
            previews: agent_actions::previews(),
            volumes: live.volumes,
            stacks: store,
            runner: &runner,
            images: &images,
            caps: super::vm::caps_level(&super::vm::machine_of(&me.chat)),
            cap_mb,
            now_ms: agent_reads::now_ms(),
        };
        f(&ctx, live)
    })
    .unwrap_or_else(down);
    // Every stack change (up, down, a project or service action) ends here: the rows and the
    // agents' reads show it now, not when a tab next lists them.
    super::inventory::services_changed();
    out
}

/// A stack tool: the caller (a `conv_id` argument is `untrusted_caller`), the Allow card for
/// a change, then `stack_call` on a blocking thread.
async fn stack_tool(args: Value, who: Value, change: Option<String>, download: bool, f: impl FnOnce(&stacks::Ctx, &Value) -> Value + Send + 'static) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    if let Some(no) = later(&args, super::vm::Later::Stacks) {
        return no;
    }
    let sandbox = match super::paths::sandbox_dir(&me.chat, false) {
        Ok(dir) => dir,
        Err(why) => return refused(&args, why),
    };
    let changes = change.is_some();
    if let Some(what) = change {
        let why = approved(&who, &what, &arg_str(&args, "name")).await;
        if !why.is_empty() {
            return refused(&args, why);
        }
    }
    let asked = args.clone();
    let out = tokio::task::spawn_blocking(move || {
        // A read (the logs) never waits for a change.
        if !changes {
            return stack_call(&me, &sandbox, false, |ctx| f(ctx, &asked));
        }
        let chat = me.chat.clone();
        if !download {
            let name = arg_str(&asked, "name").trim().to_string();
            let up_again = || stacks::production().is_ok_and(|all| all.get(&chat, &name).is_some());
            return capped_stack_down(&chat, &name, up_again, STACK_UP_CAP, move || stack_call(&me, &sandbox, false, |ctx| f(ctx, &asked)));
        }
        let key = stacks::asked_key(&sandbox, &arg_str(&asked, "file"), &arg_str(&asked, "name"), &arg_str(&asked, "revision"));
        capped_stack_call(&chat, &key, STACK_UP_CAP, move || stack_call(&me, &sandbox, true, |ctx| f(ctx, &asked)))
    })
    .await;
    reply(&args, &out.unwrap_or_else(|_| agent_reads::failed("The stack tool stopped unexpectedly.", "internal")))
}

/// How long `sandbox_stack_up` and `sandbox_stack_down` hold their call: under the agents' 120 s tool wait. A VM wake
/// on macOS (`stacks::wake_vm`) never came back in CI, so every call hung past 120 s and each
/// retry stacked another waiting thread.
const STACK_UP_CAP: std::time::Duration = std::time::Duration::from_secs(90);

/// What a stack call past its cap (or one asked while the chat's last is still going) answers.
pub const STACK_STILL_RUNNING: &str = "The stack call is still running (Ducky's VM is waking or docker-compose is downloading); it goes on by itself. Call sandbox_stack_up again in a minute.";

/// The same for `sandbox_stack_down`.
const STACK_STILL_GOING_DOWN: &str = "The stack call is still running (docker-compose is still at work on this chat's stacks); it goes on by itself. Call sandbox_stack_down again in a minute.";

/// The chats with a stack call running now.
static STACKS_IN_FLIGHT: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// `chat`'s place in [`STACKS_IN_FLIGHT`], given back when its work ends (or panics).
struct InFlight(String);

impl Drop for InFlight {
    fn drop(&mut self) {
        STACKS_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| c != &self.0);
    }
}

/// A stack call that ran past its cap: its answer once it ended, for the chat's next call
/// that asks the same (`stacks::asked_key`).
struct Ended {
    chat: String,
    key: String,
    at: std::time::Instant,
    answer: Value,
}

/// The answers of stack calls that ended after their caller was told [`STACK_STILL_RUNNING`].
static STACKS_ENDED: std::sync::Mutex<Vec<Ended>> = std::sync::Mutex::new(Vec::new());

/// How long an ended call's answer waits for its retry: a preview's own lifetime.
const ENDED_KEPT: std::time::Duration = std::time::Duration::from_millis(agent_actions::PREVIEW_TTL_MS);

/// `chat`'s answer for `key` from a call that ran past its cap, taken once. A check's answer
/// whose preview has run out is dropped: its revision could no longer be applied.
fn take_ended(chat: &str, key: &str) -> Option<Value> {
    let now = agent_reads::now_ms();
    let mut ended = STACKS_ENDED.lock().unwrap_or_else(|e| e.into_inner());
    ended.retain(|e| e.at.elapsed() < ENDED_KEPT && e.answer["expires_ms"].as_u64().is_none_or(|until| until > now));
    let at = ended.iter().position(|e| e.chat == chat && e.key == key)?;
    Some(ended.remove(at).answer)
}

/// Where a capped call stands between its caller and its work.
enum Handed {
    Waiting,
    /// The caller was told [`STACK_STILL_RUNNING`]: the work's answer goes to [`STACKS_ENDED`].
    GaveUp,
    /// The work ended in time (or just as the cap passed): the caller gets this.
    Done(Value),
}

/// `work` for `chat`, answered within `cap` (`project_services::within`): past it the call
/// answers [`STACK_STILL_RUNNING`] and the work finishes on its own thread. While it runs, the
/// chat's next stack call answers the same at once instead of starting a second wake.
///
/// Once that work has ended, the chat's next call with the same `key` (`stacks::asked_key`)
/// answers the work's own result (Ok or its error). An apply run again would answer
/// `preview_stale`: it made the services itself, so the generations its preview was pinned to
/// moved. A check run again outlasts the cap again: on a PC where it takes longer than `cap`,
/// every retry started a new one and the stack never came up. Any other key (or none) runs
/// as asked.
fn capped_stack_call(chat: &str, key: &str, cap: std::time::Duration, work: impl FnOnce() -> Value + Send + 'static) -> Value {
    capped_call(chat, key, cap, || agent_reads::failed(STACK_STILL_RUNNING, "busy"), |_| true, work)
}

/// [`capped_stack_call`] for taking `chat`'s stack `name` down. An earlier down's "done" that
/// nobody heard is dropped when the stack is up again since (`up_again`): that one is taken down.
fn capped_stack_down(chat: &str, name: &str, up_again: impl Fn() -> bool, cap: std::time::Duration, work: impl FnOnce() -> Value + Send + 'static) -> Value {
    let key = format!("down {name}");
    STACKS_ENDED.lock().unwrap_or_else(|e| e.into_inner()).retain(|e| !(e.chat == chat && e.key == key && e.answer["ok"] == true && up_again()));
    capped_call(chat, &key, cap, || agent_reads::failed(STACK_STILL_GOING_DOWN, "busy"), |_| true, work)
}

/// [`capped_stack_call`] for any work of `chat` (its own name for it): `still` is what a caller
/// hears past the cap, and `keep` says which answers wait for the next call.
fn capped_call(chat: &str, key: &str, cap: std::time::Duration, still: impl Fn() -> Value, keep: fn(&Value) -> bool, work: impl FnOnce() -> Value + Send + 'static) -> Value {
    use std::sync::{Arc, Mutex};
    let key = key.trim().to_string();
    let held = {
        let mut busy = STACKS_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        if busy.iter().any(|c| c == chat) {
            return still();
        }
        if let Some(answer) = Some(&key).filter(|k| !k.is_empty()).and_then(|k| take_ended(chat, k)) {
            return answer;
        }
        busy.push(chat.to_string());
        InFlight(chat.to_string())
    };
    let handed = Arc::new(Mutex::new(Handed::Waiting));
    let theirs = handed.clone();
    let owner = chat.to_string();
    super::project_services::within(
        cap,
        move || {
            // Dropped last: the answer is kept before the chat's next call may start.
            let _held = held;
            let answer = work();
            let mut state = theirs.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*state, Handed::GaveUp) {
                if !key.is_empty() && keep(&answer) {
                    STACKS_ENDED.lock().unwrap_or_else(|e| e.into_inner()).push(Ended { chat: owner, key, at: std::time::Instant::now(), answer: answer.clone() });
                }
            } else {
                *state = Handed::Done(answer.clone());
            }
            answer
        },
        || {
            let mut state = handed.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *state, Handed::GaveUp) {
                Handed::Done(answer) => answer,
                _ => still(),
            }
        },
    )
}

/// `sandbox_stack_up(file, name, revision="")`.
async fn sandbox_stack_up(args: Value, who: Value) -> Value {
    let what = format!("Start the stack {} from {}", arg_str(&args, "name"), arg_str(&args, "file"));
    stack_tool(args, who, Some(what), true, |ctx, a| {
        let out = stacks::stack_up(ctx, &arg_str(a, "file"), &arg_str(a, "name"), &arg_str(a, "revision"));
        // The check (no revision) starts nothing: no line.
        if !arg_str(a, "revision").trim().is_empty() {
            noted(&ctx.me.chat, &arg_str(a, "name"), super::events::Kind::Lifecycle, "up", &out);
        }
        out
    })
    .await
}

/// `sandbox_stack_down(name)`: named volumes keep their data.
async fn sandbox_stack_down(args: Value, who: Value) -> Value {
    let what = format!("Take down the stack {}", arg_str(&args, "name"));
    stack_tool(args, who, Some(what), false, |ctx, a| {
        let out = stacks::stack_down(ctx, &arg_str(a, "name"));
        noted(&ctx.me.chat, &arg_str(a, "name"), super::events::Kind::Lifecycle, "down", &out);
        out
    })
    .await
}

// ── volume attach (`volumes::attach`): attach and detach are changes ──────────────────────────

use super::volumes::attach::{self as volume_attach, Target};

/// The chat's attach targets on the live engine: its stacks that are up (one service recreated
/// through `stacks::reapply`) and its saved containers (`containers::remount`).
struct LiveTargets<'a, 'b> {
    stack: &'a stacks::Ctx<'b>,
    live: &'a super::containers::Ctx<'b>,
}

impl volume_attach::Targets for LiveTargets<'_, '_> {
    fn exists(&self, target: &Target) -> bool {
        match target {
            Target::Service { stack, service } => stacks::has_service(self.stack, stack, service),
            Target::Container { name } => super::containers::known(self.live, name).is_some(),
        }
    }

    /// The backup's own writer check: running containers that mount the engine volume.
    fn running(&self, engine: &str) -> Result<Vec<String>, String> {
        let io = super::panel::podman_io(&super::vm::machine_of(&self.stack.me.chat)).ok_or("the container engine is not running")?;
        super::backup::VolumeIo::writers(&io, engine)
    }

    fn runs_as(&self, target: &Target, container: &str) -> bool {
        match target {
            Target::Service { stack, service } => {
                let project = stacks::project_name(&self.stack.me.chat, stack);
                container.starts_with(&format!("{project}-{service}-")) || container.starts_with(&format!("{project}_{service}_"))
            }
            Target::Container { name } => super::containers::known(self.live, name).is_some_and(|rec| rec.container == container),
        }
    }

    fn apply(&self, target: &Target) -> Result<(), String> {
        match target {
            Target::Service { stack, service } => stacks::reapply(self.stack, stack, service),
            Target::Container { name } => {
                let chat = self.stack.me.chat.as_str();
                let rec = super::containers::known(self.live, name).ok_or_else(|| format!("No saved container '{name}' in this chat."))?;
                // Its data volumes are declared under the project it was made in.
                let project = self.live.volumes.list(chat).into_iter().find(|v| v.mounts.contains(&rec.container)).map_or_else(|| chat.to_string(), |v| v.key.project);
                let ctx = super::containers::Ctx { project: &project, ..*self.live };
                super::containers::remount(&ctx, name).map(|_| ()).map_err(|problem| match problem {
                    super::containers::Problem::Refused(why) => why,
                    super::containers::Problem::Conflict { port, .. } => format!("port {port} is taken on this PC"),
                })
            }
        }
    }
}

/// One attach or detach for `me` (`volume`, `target`, and for an attach `mode` and `path`).
/// Blocks: call from `spawn_blocking`.
fn volume_change(me: &agent_reads::Caller, sandbox: &std::path::Path, attach: bool, args: &Value) -> Value {
    let (volume, target) = (arg_str(args, "volume"), arg_str(args, "target"));
    stack_call_with(me, sandbox, false, |ctx, live| {
        let targets = LiveTargets { stack: ctx, live };
        let now = ctx.now_ms / 1000;
        if attach {
            volume_attach::attach(ctx.volumes, &targets, &me.chat, &volume, &target, &arg_str(args, "mode"), &arg_str(args, "path"), now)
        } else {
            volume_attach::detach(ctx.volumes, &targets, &me.chat, &volume, &target, now)
        }
    })
}

async fn volume_tool(args: Value, who: Value, attach: bool) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let sandbox = match super::paths::sandbox_dir(&me.chat, false) {
        Ok(dir) => dir,
        Err(why) => return refused(&args, why),
    };
    let (volume, target) = (arg_str(&args, "volume"), arg_str(&args, "target"));
    let what = if attach {
        let mode = if arg_str(&args, "mode").trim().is_empty() { "ro".to_string() } else { arg_str(&args, "mode") };
        format!("Attach the volume {volume} to {target} ({mode})")
    } else {
        format!("Detach the volume {volume} from {target} (its data stays)")
    };
    let why = approved(&who, &what, &volume).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let (asked, chat) = (args.clone(), me.chat.clone());
    let out = tokio::task::spawn_blocking(move || volume_change(&me, &sandbox, attach, &asked)).await;
    let out = out.unwrap_or_else(|_| agent_reads::failed("The volume tool stopped unexpectedly.", "internal"));
    noted(&chat, &volume, super::events::Kind::Lifecycle, if attach { "attach" } else { "detach" }, &out);
    reply(&args, &out)
}

/// `sandbox_volume_attach(volume, target, mode='ro', path='')`: one of this chat's named
/// volumes into another stack's service or a lone container of this chat.
async fn sandbox_volume_attach(args: Value, who: Value) -> Value {
    volume_tool(args, who, true).await
}

/// `sandbox_volume_detach(volume, target)`: the target is recreated without it; data stays.
async fn sandbox_volume_detach(args: Value, who: Value) -> Value {
    volume_tool(args, who, false).await
}

/// The Volumes page's Attach / Detach for `chat` (`panel`'s `sandbox_volume_attach` /
/// `sandbox_volume_detach`): the agent tools' own code and checks, without their Allow card
/// (the person clicked it). Only `chat`'s own volumes and targets.
pub(crate) async fn tab_volume_action(chat: &str, attach: bool, args: Value) -> Value {
    let me = agent_reads::Caller { chat: chat.to_string(), project: chat.to_string() };
    let sandbox = match super::paths::sandbox_dir(chat, false) {
        Ok(dir) => dir,
        Err(why) => return json!({"ok": false, "code": "invalid", "error": why}),
    };
    tokio::task::spawn_blocking(move || volume_change(&me, &sandbox, attach, &args))
        .await
        .unwrap_or_else(|_| json!({"ok": false, "code": "unknown", "error": "The volume action stopped unexpectedly."}))
}

// ── the chat's own kind cluster (`vm::cluster`): every call a change ──────────────────────────

/// The caller and its cluster's owner key; the cluster's name is always
/// `cluster::cluster_name(owner)`, never an argument.
fn cluster_owner(args: &Value, who: &Value) -> Result<(agent_reads::Caller, super::vm::OwnerKey), Value> {
    let me = changer(args, who)?;
    let owner = agent_actions::owner(&me);
    Ok((me, owner))
}

/// This chat has a cluster to act on (registered, or its kubeconfig kept from before a
/// restart): a read of the registry and one file, nothing started.
fn has_cluster(owner: &super::vm::OwnerKey) -> bool {
    let name = cluster::cluster_name(owner);
    cluster::list().iter().any(|(n, o, _)| *n == name && o == owner) || cluster::MACHINE.kubeconfig(&name).is_file()
}

/// The version and nodes a start asks for, as `cluster_options::agent` takes them; `None`: neither.
fn cluster_choice(args: &Value) -> Option<Value> {
    let (version, nodes) = (arg_str(args, "version").trim().to_string(), args.get("nodes").and_then(Value::as_i64).unwrap_or(0));
    let mut set = json!({"action": "set"});
    if !version.is_empty() {
        set["version"] = json!(version);
    }
    if nodes != 0 {
        set["nodes"] = json!(nodes);
    }
    (set.as_object().map_or(0, serde_json::Map::len) > 1).then_some(set)
}

/// `sandbox_k8s_start(version="", nodes=0)`: the choice is saved first (one that would make an
/// existing cluster again is the person's, so it is refused), then a `cluster-start` job through `project_services::submit` (the tab's
/// path); a PC that can't run clusters answers `cluster::refusal`'s sentence unchanged. While a
/// start is under way the call only hears how far it is: no second card for that.
async fn sandbox_k8s_start(args: Value, who: Value) -> Value {
    let (_, owner) = match cluster_owner(&args, &who) {
        Ok(it) => it,
        Err(no) => return reply(&args, &no),
    };
    if let Some(no) = later(&args, super::vm::Later::Cluster) {
        return no;
    }
    let choice = cluster_choice(&args);
    if choice.is_none() {
        if let Some(said) = start_under_way(&owner).await {
            return reply(&args, &said);
        }
    }
    // An agent's own call waits for the card as long as the person takes. Any other caller comes
    // through the panel's `sandbox_call`, where a silent wait looks like a dead one.
    let agent = who["run_id"].as_str().is_some_and(|run| !run.is_empty());
    let cap = if agent { CLUSTER_START_CAP } else { CLUSTER_PAGE_CAP };
    let work = allowed_start(who, owner.clone(), choice, cap);
    if agent {
        return reply(&args, &work.await);
    }
    let said = answered_within(&cluster::cluster_name(&owner), cap, work).await;
    let said = match said {
        Some(said) => said,
        None => start_under_way(&owner).await.unwrap_or_else(waits_for_allow),
    };
    reply(&args, &said)
}

/// The Allow card, the choice saved, then the start: what `sandbox_k8s_start` answers.
async fn allowed_start(who: Value, owner: super::vm::OwnerKey, choice: Option<Value>, cap: Duration) -> Value {
    let mut detail = cluster::cluster_name(&owner);
    if let Some(set) = &choice {
        let said = |key: &str, word: &str| set.get(key).map(|v| format!("\n{word}: {}", pystr(v))).unwrap_or_default();
        detail.push_str(&format!("{}{}", said("version", "Kubernetes"), said("nodes", "Nodes")));
    }
    let why = approved(&who, "Start this sandbox's Kubernetes cluster", &detail).await;
    if !why.is_empty() {
        return json!({"ok": false, "error": why});
    }
    if let Some(set) = choice {
        let out = super::cluster_options::agent(set, who).await;
        if out["ok"] != true {
            return out;
        }
    }
    start_cluster_job(owner, cap).await
}

/// The clusters a call of [`answered_within`] is still asking or starting for.
static CLUSTERS_ASKED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// A cluster's place in [`CLUSTERS_ASKED`], given back when its call ends (or panics).
struct Asked(String);

impl Drop for Asked {
    fn drop(&mut self) {
        CLUSTERS_ASKED.lock().unwrap_or_else(|e| e.into_inner()).retain(|c| c != &self.0);
    }
}

/// `work` for the cluster `name`, heard for `cap`; None when it takes longer, or when an earlier
/// call's work for it goes on (this one's is dropped unstarted, so no second card). Work that
/// outlives its caller goes on, and its no is the next call's answer.
async fn answered_within(name: &str, cap: Duration, work: impl std::future::Future<Output = Value> + Send + 'static) -> Option<Value> {
    let held = {
        let mut asked = CLUSTERS_ASKED.lock().unwrap_or_else(|e| e.into_inner());
        if asked.iter().any(|c| c == name) {
            return None;
        }
        asked.push(name.to_string());
        Asked(name.to_string())
    };
    let (tell, heard) = tokio::sync::oneshot::channel();
    let of = format!("cluster {name}");
    tokio::spawn(async move {
        let _held = held;
        if let Err(answer) = tell.send(work.await) {
            if answer["ok"] != true {
                STACKS_ENDED.lock().unwrap_or_else(|e| e.into_inner()).push(Ended { chat: of, key: "start".into(), at: std::time::Instant::now(), answer });
            }
        }
    });
    match tokio::time::timeout(cap, heard).await {
        Ok(answer) => Some(answer.unwrap_or_else(|_| agent_reads::failed("The cluster's start stopped unexpectedly.", "internal"))),
        Err(_) => None,
    }
}

/// What a caller hears whose start still waits for the person.
fn waits_for_allow() -> Value {
    json!({
        "ok": true, "state": "waiting_for_allow",
        "note": "Nothing has started yet: the Allow card for this cluster is still open in its chat. The cluster starts by itself once the person allows it. Call sandbox_k8s_start again to hear how far it is.",
    })
}

/// `owner`'s start that goes on now, or the failure of one nobody heard; None: neither. Starts
/// nothing.
async fn start_under_way(owner: &super::vm::OwnerKey) -> Option<Value> {
    let (name, chat) = (cluster::cluster_name(owner), owner.chat.clone());
    let look = move || {
        let of = format!("cluster {name}");
        if STACKS_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).contains(&of) {
            return Some(with_vm_step(cluster_on_its_way(&super::project_services::operations().list(&chat), &name), cluster::vm_step()));
        }
        take_ended(&of, "start")
    };
    tokio::task::spawn_blocking(look).await.ok().flatten()
}

/// How long `sandbox_k8s_start` holds its call. A first start makes the clusters' own VM and
/// downloads Kubernetes: 289 s on a Windows PC, over 20 minutes on a Linux one, where the caller
/// heard nothing until its own limit cut it off.
const CLUSTER_START_CAP: Duration = Duration::from_secs(90);
/// The same for the Clusters page and `sandbox_call`, which say soon how far it is.
const CLUSTER_PAGE_CAP: Duration = Duration::from_secs(20);
/// The longest a cluster start waits for Ducky's Linux VM to be set up for the first time.
const CLUSTER_VM_WAIT: Duration = Duration::from_secs(45 * 60);

/// `owner`'s `cluster-start` job, answered within `cap`: past it the start goes on by itself and
/// the answer names its job ([`cluster_on_its_way`]). A call meanwhile hears the same and starts
/// no second one; one that failed after its caller left is the next call's answer.
async fn start_cluster_job(owner: super::vm::OwnerKey, cap: Duration) -> Value {
    use super::project_services as ps;
    let runtime = tokio::runtime::Handle::try_current().ok();
    let out = tokio::task::spawn_blocking(move || {
        let (name, chat) = (cluster::cluster_name(&owner), owner.chat.clone());
        let still = || with_vm_step(cluster_on_its_way(&ps::operations().list(&chat), &name), cluster::vm_step());
        capped_call(&format!("cluster {name}"), "start", cap, still, |answer| answer["ok"] != true, move || {
            // Its own thread: what the job tells and counts needs the app's runtime.
            let _runtime = runtime.as_ref().map(tokio::runtime::Handle::enter);
            failed_job_is_not_ok(finished(Ok(start_cluster_now(owner))))
        })
    })
    .await;
    out.unwrap_or_else(|_| agent_reads::failed("The cluster's start stopped unexpectedly.", "internal"))
}

/// The last thing the start of the clusters' own VM said (`cluster::vm_step`), so 22 silent
/// minutes (Linux, Dec 24 2026) name what they are spent on.
fn with_vm_step(mut answer: Value, step: Option<String>) -> Value {
    if let Some(step) = step {
        answer["note"] = json!(format!("{} The cluster's VM last said: {}.", answer["note"].as_str().unwrap_or_default(), step.trim_end_matches('.')));
        answer["vm_step"] = json!(step);
    }
    answer
}

/// What a caller hears while the cluster `name` is still coming up: the job to follow, or that
/// the VM it needs is made first.
fn cluster_on_its_way(jobs: &[super::operations::Job], name: &str) -> Value {
    use super::operations::JobState;
    let live = jobs.iter().rev().find(|job| job.resource == name && job.key.0.starts_with("cluster-start/") && matches!(job.state, JobState::Queued | JobState::Running));
    match live {
        Some(job) => json!({
            "ok": true, "state": "starting", "job": super::project_services::job_json(job, None), "fallback": null,
            "note": format!("The cluster is still starting and goes on by itself. The first start makes a Linux VM of its own and downloads Kubernetes, which can take many minutes. sandbox_job_status(id={}) follows it; sandbox_k8s works once it has succeeded.", job.id),
        }),
        None => json!({
            "ok": true, "state": "setting_up",
            "note": "Ducky's Linux VM is being set up first, which takes a few minutes; the cluster starts by itself after it. Call sandbox_k8s_start again in a few minutes: it answers how far it is.",
        }),
    }
}

/// Waits until `wake` finds Ducky's VM up: a first set-up says "try again" for minutes, and a job
/// that took that for its answer failed while the set-up went on. Any other refusal ends it.
#[allow(clippy::disallowed_methods)] // sleeps on the start's own thread
fn once_the_vm_is_up(limit: Duration, pause: Duration, mut wake: impl FnMut() -> super::vm::VmResult<()>) -> Result<(), String> {
    use super::vm::{engine::TRY_AGAIN, VmError};
    let began = std::time::Instant::now();
    loop {
        match wake() {
            Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN && began.elapsed() < limit => std::thread::sleep(pause),
            done => return done.map_err(|why| why.to_string()),
        }
    }
}

/// The start itself, through `project_services::submit`. Blocks until the cluster runs.
fn start_cluster_now(owner: super::vm::OwnerKey) -> Result<Value, String> {
    use super::project_services::{self as ps, Change, Input, Verb};
    // Before the VM: a PC that can't run a cluster sets nothing up for one. Every cluster is in the
    // shared machine, whatever machine its chat has.
    ps::checks().cluster()?;
    once_the_vm_is_up(CLUSTER_VM_WAIT, Duration::from_secs(5), || super::vm::vm().wake())?;
    let resource = cluster::cluster_name(&owner);
    let seen = ps::checks().generation(&owner, &resource)?;
    let change = Change {
        request: crate::api::uuid4(),
        owner,
        resource,
        seen,
        verb: Verb::ClusterStart,
        args: Vec::new(),
        input: Input::None,
        grant: None,
        last_good: None,
        temps: Vec::new(),
    };
    ps::submit(ps::operations(), ps::checks(), change)
}

/// The calls that need this chat's cluster to exist: no card for one that isn't there.
async fn on_my_cluster(args: &Value, who: &Value, what: &str) -> Result<(super::vm::OwnerKey, std::path::PathBuf), Value> {
    let (owner, sandbox) = own_cluster(args, who)?;
    let why = approved(who, what, &cluster::cluster_name(&owner)).await;
    if !why.is_empty() {
        return Err(json!({"ok": false, "error": why}));
    }
    Ok((owner, sandbox))
}

/// This chat's cluster and sandbox folder, with every check but the Allow card.
fn own_cluster(args: &Value, who: &Value) -> Result<(super::vm::OwnerKey, std::path::PathBuf), Value> {
    let (me, owner) = cluster_owner(args, who)?;
    if let Some(why) = super::vm::refusal_here(super::vm::Later::Cluster) {
        return Err(json!({"ok": false, "error": why}));
    }
    let sandbox = super::paths::sandbox_dir(&me.chat, false).map_err(|why| json!({"ok": false, "error": why}))?;
    if !has_cluster(&owner) {
        return Err(json!({"ok": false, "error": cluster::NO_CLUSTER}));
    }
    Ok((owner, sandbox))
}

/// `sandbox_k8s(command)`: one checked kubectl or helm command against this chat's cluster.
async fn sandbox_k8s(args: Value, who: Value) -> Value {
    let line = arg_str(&args, "command");
    match on_my_cluster(&args, &who, &format!("Run on this sandbox's cluster: {line}")).await {
        Ok((owner, sandbox)) => reply(&args, &cluster::MACHINE.command(&owner, &line, &sandbox).await),
        Err(no) => reply(&args, &no),
    }
}

/// `sandbox_k8s_load(tag)`: this chat's built image (`cluster::image_for`) into its cluster.
async fn sandbox_k8s_load(args: Value, who: Value) -> Value {
    let tag = Some(arg_str(&args, "tag")).filter(|t| !t.is_empty()).unwrap_or_else(|| arg_str(&args, "image"));
    match on_my_cluster(&args, &who, &format!("Load the image {tag} into this sandbox's cluster")).await {
        Ok((owner, _)) => match image_beside_the_cluster(&owner, &tag).await {
            Ok(()) => reply(&args, &cluster::MACHINE.load_image(&owner, &tag).await),
            Err(why) => refused(&args, why),
        },
        Err(no) => reply(&args, &no),
    }
}

/// Every cluster is in the shared machine: an image built in a sandbox's own one goes there first.
async fn image_beside_the_cluster(owner: &super::vm::OwnerKey, tag: &str) -> Result<(), String> {
    // A tag that isn't one is refused by the load itself.
    let Ok(image) = cluster::image_for(owner, tag) else { return Ok(()) };
    let chat = owner.chat.clone();
    let carried = tokio::task::spawn_blocking(move || match super::vm::machine_of(&chat) {
        super::vm::Machine::Shared => Ok(()),
        own => super::image_archive::carry(&image, &own, &super::vm::Machine::Shared),
    });
    carried.await.unwrap_or_else(|e| Err(e.to_string())).map_err(|why| format!("{tag} could not be taken from this sandbox's own machine to the cluster's: {why}"))
}

/// `sandbox_k8s_stop(remove=false)`: stops this chat's cluster and keeps its work
/// (`cluster::halt_cluster`); `remove` deletes it, never while it holds claims.
async fn sandbox_k8s_stop(args: Value, who: Value) -> Value {
    let remove = arg_bool(&args, "remove");
    match on_my_cluster(&args, &who, stop_card(remove)).await {
        Ok((owner, sandbox)) if remove => reply(&args, &stop_cluster(owner, sandbox).await),
        Ok((owner, _)) => reply(&args, &cluster::MACHINE.halt_cluster(&owner).await),
        Err(no) => reply(&args, &no),
    }
}

/// The Allow card's words: a delete never looks like a stop.
fn stop_card(remove: bool) -> &'static str {
    if remove {
        "Delete this sandbox's test cluster and everything in it"
    } else {
        "Stop this sandbox's test cluster (its work is kept)"
    }
}

/// Deletes `owner`'s cluster unless it holds claims (`cluster::stop_cluster`). Kept named
/// volumes live outside it and don't block that: they are only counted for the answer
/// (`containers::with_live`; a count that can't be read keeps the cluster).
async fn stop_cluster(owner: super::vm::OwnerKey, sandbox: std::path::PathBuf) -> Value {
    let (chat, project) = (owner.chat.clone(), owner.sandbox.clone());
    let retained = tokio::task::spawn_blocking(move || super::containers::with_live(&chat, &project, &sandbox, |live| live.volumes.list(&chat).len()))
        .await
        .unwrap_or_else(|_| Err("the volume list stopped unexpectedly".into()));
    cluster::MACHINE.stop_cluster(&owner, retained).await
}

/// The Clusters page's overview `seen` of `chat`, while a start of its cluster goes on (an agent's
/// too): `starting`, never `none`, `stopped` or kubectl's error about a cluster half made. Reads
/// only: a failure nobody heard stays for the next start's answer.
pub(crate) fn overview_while_starting(chat: &str, seen: Value) -> Value {
    let Ok((_, owner)) = cluster_owner(&json!({}), &json!({"conv_id": chat})) else { return seen };
    let of = format!("cluster {}", cluster::cluster_name(&owner));
    if seen["state"] == "running" || !STACKS_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).contains(&of) {
        return seen;
    }
    json!({"ok": true, "state": "starting", "cluster": seen["cluster"], "workloads": [], "claims": []})
}

/// The Clusters page's actions (`KubernetesPane.tsx`), in the order it shows them.
/// `claim_delete` is the person's only: an agent never deletes kept data (`kind::check_command`).
pub(crate) const TAB_KUBE_ACTIONS: [&str; 8] = ["cluster_start", "cluster_stop", "cluster_remove", "apply", "workload_stop", "image_load", "logs", "claim_delete"];

/// A Clusters page button for `chat` (`panel`'s `sandbox_kube_action`): the agent tools' own
/// code and checks (`kind::check_command` included), without their Allow card: the person
/// clicked it. `page` is the page's `{target, manifest, image}`. The cluster is the chat's own,
/// keyed as the agent's start keyed it; a chat without one answers `not_found`.
pub(crate) async fn tab_kube_action(chat: &str, action: &str, page: &Value) -> Value {
    if !TAB_KUBE_ACTIONS.contains(&action) {
        return json!({"ok": false, "code": "unsupported", "error": format!("The Clusters page's '{action}' isn't served here; nothing ran.")});
    }
    // One container of a pod (the page's select): its own argv, checked before the cluster is
    // looked up or any engine call. No container: the pod's default one, as before.
    let field = |key: &str| page[key].as_str().map(str::trim).unwrap_or_default();
    let one_container = match (action, field("container")) {
        ("logs", container) if !container.is_empty() => match logs_argv(field("target"), container) {
            Ok(argv) => Some(argv),
            Err(why) => return json!({"ok": false, "code": "invalid", "error": why}),
        },
        _ => None,
    };
    let owner = cluster::list().into_iter().map(|(_, owner, _)| owner).find(|owner| owner.chat == chat).unwrap_or_else(|| super::vm::OwnerKey::new(chat.to_string(), String::new()));
    let who = json!({"conv_id": chat, "project_root": owner.sandbox});
    if action == "cluster_start" {
        if let Some(why) = super::vm::refusal_here(super::vm::Later::Cluster) {
            return json!({"ok": false, "error": why});
        }
        return start_cluster_job(owner, CLUSTER_PAGE_CAP).await;
    }
    let (owner, sandbox) = match own_cluster(&json!({}), &who) {
        Ok(it) => it,
        Err(mut no) => {
            if no["error"] == cluster::NO_CLUSTER {
                no["code"] = json!("not_found");
            }
            return no;
        }
    };
    let text = |key: &str| page[key].as_str().map(str::trim).unwrap_or_default().to_string();
    if let Some(argv) = one_container {
        return with_lines(cluster::MACHINE.run_argv(&owner, argv).await);
    }
    let line = match action {
        "cluster_stop" => return cluster::MACHINE.halt_cluster(&owner).await,
        "cluster_remove" => return stop_cluster(owner, sandbox).await,
        "image_load" => return cluster::MACHINE.load_image(&owner, &text("image")).await,
        // A person deletes a PersistentVolumeClaim's kept data here; the agent's kubectl may not.
        "claim_delete" => {
            return match claim_argv(&text("target")) {
                Ok(argv) => with_lines(cluster::MACHINE.run_argv(&owner, argv).await),
                Err(why) => json!({"ok": false, "code": "invalid", "error": why}),
            }
        }
        "apply" => kube_line("apply", &text("manifest")),
        _ => kube_line(action, &text("target")),
    };
    match line {
        Ok(line) => with_lines(cluster::MACHINE.command(&owner, &line, &sandbox).await),
        Err(why) => json!({"ok": false, "code": "invalid", "error": why}),
    }
}

/// The kubectl line for a page id: a manifest path (from the sandbox folder), a workload
/// `namespace/kind/name`, a pod `namespace/name` or a bare pod name.
fn kube_line(action: &str, id: &str) -> Result<String, String> {
    let parts: Vec<&str> = id.split('/').collect();
    if id.is_empty() || id.chars().any(|c| c.is_whitespace() || c == '\'' || c == '"') || (action != "apply" && parts.iter().any(|p| p.is_empty())) {
        return Err(format!("'{id}' is not something the Clusters page can {action}; nothing ran."));
    }
    match (action, parts.as_slice()) {
        ("apply", _) => Ok(format!("kubectl apply -f {id}")),
        ("workload_stop", [namespace, kind, name]) => Ok(format!("kubectl delete -n {namespace} {}/{name}", kind.to_ascii_lowercase())),
        ("logs", [namespace, pod]) => Ok(format!("kubectl logs -n {namespace} {pod} --tail=500")),
        ("logs", [pod]) => Ok(format!("kubectl logs {pod} --tail=500")),
        _ => Err(format!("'{id}' is not a {} id; nothing ran.", if action == "logs" { "pod" } else { "workload" })),
    }
}

/// `kubectl delete pvc` for a claim id `namespace/name` (or `name` in `default`), built here,
/// never from words the page sends: a namespace and a name of Kubernetes' own characters.
fn claim_argv(id: &str) -> Result<Vec<String>, String> {
    let (namespace, name) = id.split_once('/').unwrap_or(("default", id));
    let fits = |part: &str| !part.is_empty() && part.len() <= 253 && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b));
    if !fits(namespace) || !fits(name) {
        return Err(format!("'{id}' is not a claim id; nothing ran."));
    }
    Ok(["kubectl", "delete", "pvc", name, "-n", namespace, "--wait=true"].map(String::from).into())
}

/// `kubectl logs` for one container of a pod `namespace/pod` (or `pod`), built here as argv:
/// the namespace and pod in Kubernetes' own characters, the container a container name
/// (lowercase letters, digits, `-`, at most 63, alphanumeric at both ends).
fn logs_argv(target: &str, container: &str) -> Result<Vec<String>, String> {
    let (namespace, pod) = match target.split_once('/') {
        Some((namespace, pod)) => (Some(namespace), pod),
        None => (None, target),
    };
    let fits = |part: &str| !part.is_empty() && part.len() <= 253 && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b));
    if !fits(pod) || namespace.is_some_and(|ns| !fits(ns)) {
        return Err(format!("'{target}' is not a pod id; nothing ran."));
    }
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let bytes = container.as_bytes();
    let named = !bytes.is_empty() && bytes.len() <= 63 && alnum(bytes[0]) && alnum(bytes[bytes.len() - 1]) && bytes.iter().all(|&b| alnum(b) || b == b'-');
    if !named {
        return Err(format!("'{container}' is not a container name; nothing ran."));
    }
    let mut argv: Vec<String> = vec!["kubectl".into(), "logs".into()];
    if let Some(namespace) = namespace {
        argv.extend(["-n".into(), namespace.into()]);
    }
    argv.extend([pod.into(), "-c".into(), container.into(), "--tail=500".into()]);
    Ok(argv)
}

/// A command's `output` as the page's `lines` too.
fn with_lines(mut out: Value) -> Value {
    if let Some(text) = out["output"].as_str() {
        out["lines"] = json!(text.lines().collect::<Vec<_>>());
    }
    out
}

// ── the sandbox's OS (`vm::image::BOX_OSES`, `walls::level::choose_os`) ─────────────────────

/// The Linux boxes a sandbox can be set to: none while a box OS is not in this version.
fn os_choices() -> Vec<Value> {
    if super::vm::not_in_this_version(super::vm::Later::BoxOs).is_some() {
        return Vec::new();
    }
    super::vm::image::BOX_OSES.iter().map(|os| json!({"id": os.id, "label": os.label})).collect()
}

/// The id to save for `os`: `""` for this PC's own OS (`""` or `"pc"`), else a box OS id.
fn os_choice(os: &str) -> Result<(&'static str, &'static str), Value> {
    match os {
        "" | "pc" => Ok(("", "this PC's own OS")),
        id => super::vm::image::BOX_OSES.iter().find(|o| o.id == id).map(|o| (o.id, o.label)).ok_or_else(|| {
            let ids: Vec<&str> = super::vm::image::BOX_OSES.iter().map(|o| o.id).collect();
            json!({"ok": false, "code": "bad_request", "error": format!("No sandbox OS {id:?}: choose one of {}, or \"pc\" for this PC's own OS.", ids.join(", ")), "choices": os_choices()})
        }),
    }
}

/// `sandbox_os(os)`: without `os` the chat's choice and the choices (a read, no card); with
/// it, the Allow card (a box and the native walls have different network rules), then the
/// choice is saved. Starts nothing: the next command runs in the new OS.
async fn sandbox_os(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let Some(os) = args.get("os").filter(|v| !v.is_null()) else {
        let chat = me.chat.clone();
        let now = tokio::task::spawn_blocking(move || super::walls::level::chosen_os(&chat)).await.unwrap_or_default();
        return reply(&args, &json!({"ok": true, "os": now, "choices": os_choices()}));
    };
    let asked = os.as_str().unwrap_or("?").trim();
    // A Linux box (any id but this PC's): refused before the card and before its name is
    // checked. Back to this PC (`pc`) is always allowed.
    if !matches!(asked, "" | "pc") {
        if let Some(no) = later(&args, super::vm::Later::BoxOs) {
            return no;
        }
    }
    let (id, label) = match os_choice(asked) {
        Ok(it) => it,
        Err(no) => return reply(&args, &no),
    };
    let why = approved(&who, &format!("Move this sandbox to {label}"), "Its network rules change with it; files in work stay.").await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let chat = me.chat.clone();
    let saved = tokio::task::spawn_blocking(move || super::walls::level::choose_os(&chat, id)).await;
    let out = match saved {
        Ok(Ok(())) => json!({
            "ok": true,
            "os": id,
            "note": format!("The next command runs in {label}. Files in work stay; programs installed in the old box are gone."),
        }),
        Ok(Err(why)) => json!({"ok": false, "error": why}),
        Err(_) => agent_reads::failed("Saving the OS stopped unexpectedly.", "internal"),
    };
    reply(&args, &out)
}

// ── the disk: every sandbox's size and keep note, this chat's own note ──────────────────────

/// `sandbox_disk(keep, hours, release)`: no argument reads every sandbox on this PC (size, owner
/// chat, keep note, what the next sweep does); `keep` leaves this chat's keep note for `hours`,
/// `release=true` takes it away. Only this chat's own note ever changes.
async fn sandbox_disk(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let Some(api) = crate::bridge::island_host::app() else {
        return reply(&args, &json!({"ok": false, "error": "Ducky's window didn't answer (this is not the app process). Is Ducky open?"}));
    };
    // An empty `keep` is a read, as the mode gate counts it (`catalog::is_read_call`).
    let keep = args.get("keep").and_then(Value::as_str).map(str::trim).filter(|why| !why.is_empty()).map(str::to_string);
    let release = args.get("release").and_then(Value::as_bool) == Some(true);
    let hours = args.get("hours").and_then(Value::as_f64).unwrap_or(0.0);
    reply(&args, &super::disk(api, &me.chat, keep, hours, release).await)
}

// ── one container of this chat: copy a file in, open a port, debug ──────────────────────────

/// A change on the container `args.name` names, made by its feature's `agent`: the caller first,
/// then that it is this chat's own (another chat's reads as missing, before any card), then what
/// `check` refuses, then the Allow card. The feature gets the container's own name.
async fn container_tool<F, W>(args: Value, who: Value, action: &str, check: String, card: (String, String), run: F) -> Value
where
    F: FnOnce(Value, Value) -> W,
    W: std::future::Future<Output = Value>,
{
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    fresh(&["service"]).await;
    let asked = arg_str(&args, "name");
    let Some(row) = my_container(&who, &asked) else {
        return reply(&args, &agent_reads::failed(&format!("No container {asked:?} in this chat's sandbox."), "not_found"));
    };
    if !check.is_empty() {
        return refused(&args, check);
    }
    let why = approved(&who, &card.0, &card.1).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let mut fields = args.clone();
    fields["name"] = json!(row.name);
    let out = run(fields, who).await;
    noted(&me.chat, &row.name, super::events::Kind::Lifecycle, action, &out);
    reply(&args, &out)
}

/// '' when `path` (from the sandbox folder) is inside `chat`'s sandbox, else why not.
fn outside_sandbox(chat: &str, path: &str) -> String {
    match super::paths::sandbox_dir(chat, false) {
        Ok(dir) if !path.trim().is_empty() && super::paths::is_sandbox_path(&dir.join(path.trim()), chat) => String::new(),
        Ok(_) => format!("The path '{path}' is outside this chat's sandbox."),
        Err(why) => why,
    }
}

/// `sandbox_copy_in(name, path, target, replace=false)`: one file from the chat's sandbox into its
/// container; one already there is written over only with `replace`, which the card says.
async fn sandbox_copy_in(args: Value, who: Value) -> Value {
    let (name, path, target) = (arg_str(&args, "name"), arg_str(&args, "path"), arg_str(&args, "target"));
    let over = if arg_bool(&args, "replace") { ", over the file that is there" } else { "" };
    let card = (format!("Copy {path} into {name}"), format!("To {target}{over}"));
    container_tool(args, who.clone(), "copy in", outside_sandbox(&chat(&who), &path), card, super::copy_in::agent).await
}

/// `sandbox_publish(name, port)`: a running service's port on this PC's loopback, never further.
async fn sandbox_publish(args: Value, who: Value) -> Value {
    let port = args.get("port").and_then(Value::as_u64).unwrap_or(0);
    let check = if (1..=65_535).contains(&port) { String::new() } else { "port must be a number from 1 to 65535.".into() };
    let card = (format!("Open port {port} of {} on this PC", arg_str(&args, "name")), "On 127.0.0.1 only: no other device can reach it.".into());
    container_tool(args, who, "publish", check, card, super::publish::agent).await
}

/// `sandbox_debug(name, command)`: a command from a debug shell beside the container. The
/// commands `sandbox_run` never runs are refused here too.
async fn sandbox_debug(args: Value, who: Value) -> Value {
    let (name, command) = (arg_str(&args, "name"), arg_str(&args, "command"));
    let check = if command.trim().is_empty() { "command is required.".to_string() } else { refusal(&command).to_string() };
    container_tool(args, who, "debug", check, (format!("Debug {name}"), command), super::debug_shell::agent).await
}

// ── looking at an image before it runs: reads, no card ────────────────────────────────────

/// `sandbox_image_search(query)`: Docker Hub's images for the words.
async fn sandbox_image_search(args: Value, who: Value) -> Value {
    if let Err(no) = changer(&args, &who) {
        return reply(&args, &no);
    }
    if arg_str(&args, "query").trim().is_empty() {
        return reply(&args, &agent_reads::failed("query is required: a word or an image name.", "bad_request"));
    }
    reply(&args, &super::hub_search::agent(args.clone(), who).await)
}

/// `sandbox_image_report(image, kind)`: the feature behind `kind` answers, cut to the tool's cap.
async fn sandbox_image_report(args: Value, who: Value) -> Value {
    use crate::mcp::catalog::{sandbox_tool, IMAGE_REPORT_KINDS};
    if let Err(no) = changer(&args, &who) {
        return reply(&args, &no);
    }
    if arg_str(&args, "image").trim().is_empty() {
        return reply(&args, &agent_reads::failed("image is required, like alpine:3.20.", "bad_request"));
    }
    let asked = args.clone();
    let out = match arg_str(&args, "kind").trim() {
        "vulnerabilities" => super::scan::agent(asked, who).await,
        "sbom" => super::sbom::agent(asked, who).await,
        "signature" => super::signatures::agent(asked, who).await,
        "base" => super::base_update::agent(asked, who).await,
        other => agent_reads::failed(&format!("Unknown kind {other:?}; use one of {}.", IMAGE_REPORT_KINDS.join(", ")), "bad_request"),
    };
    let cap = sandbox_tool("sandbox_image_report").map_or(12_000, |tool| tool.max_output_chars);
    reply(&args, &cut_report(out, cap))
}

/// A report of at most `cap` characters: its longest list keeps its first rows (the features put
/// the worst first), `total` says how many there are and `left_out` how many are not shown.
// ponytail: only a list is cut; a report that is one long text goes out whole (none is today).
fn cut_report(mut out: Value, cap: usize) -> Value {
    let size = |v: &Value| v.to_string().chars().count();
    if size(&out) <= cap {
        return out;
    }
    let longest = out.as_object().and_then(|fields| fields.iter().filter(|(_, v)| v.is_array()).max_by_key(|(_, v)| size(v)).map(|(key, _)| key.clone()));
    let Some(key) = longest else { return out };
    let rows = out[&key].as_array().cloned().unwrap_or_default();
    // A feature that cut its own list already said how many it left out.
    let total = out["total"].as_u64().unwrap_or(0).max(rows.len() as u64 + out["left_out"].as_u64().unwrap_or(0));
    out[&key] = json!([]);
    out["total"] = json!(total);
    out["left_out"] = json!(total);
    let mut room = cap.saturating_sub(size(&out));
    let mut kept = Vec::new();
    for row in rows {
        let needs = size(&row) + 1; // its comma
        if needs > room {
            break;
        }
        room -= needs;
        kept.push(row);
    }
    out["left_out"] = json!(total - kept.len() as u64);
    out[&key] = json!(kept);
    out
}

// ── a stack's watch, a service's revisions, local AI models ──────────────────────────────

/// `sandbox_stack_watch(name, on=true)`: turning a watch on asks (it syncs, restarts and rebuilds
/// on its own from then on); turning it off never does. The feature checks whose stack it is.
async fn sandbox_stack_watch(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let name = arg_str(&args, "name").trim().to_string();
    let Some(on) = given(&args, "on", json!(true)).as_bool().filter(|_| !name.is_empty()) else {
        return reply(&args, &agent_reads::failed("name is a stack of this chat, and on is true or false.", "bad_request"));
    };
    if on {
        let why = approved(&who, &format!("Watch the stack {name}"), "Changed files are synced into its services, which restart or rebuild on their own.").await;
        if !why.is_empty() {
            return refused(&args, why);
        }
    }
    let out = super::compose_watch::agent(json!({"name": name, "on": on}), who).await;
    noted(&me.chat, &name, super::events::Kind::Lifecycle, if on { "watch" } else { "watch off" }, &out);
    reply(&args, &out)
}

/// `sandbox_revisions(service, cursor)`: a service's saved revisions, newest first. A read, no card.
async fn sandbox_revisions(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let asked = arg_str(&args, "service").trim().to_string();
    if asked.is_empty() {
        return reply(&args, &agent_reads::failed("service is required, like shop/api.", "bad_request"));
    }
    // Revisions are kept per stack: `shop/api` is the stack `shop`'s, of those the ones with `api`.
    let project = asked.split_once('/').map_or("", |(stack, _)| stack);
    let out = super::services::agent(json!({"project": project, "cursor": arg_str(&args, "cursor")}), who).await;
    // A later page may be empty; a stack from before its starts were kept has none.
    let name = asked.clone();
    let up = tokio::task::spawn_blocking(move || stacks::production().is_ok_and(|all| all.mine(&me.chat).iter().any(|stack| is_of(stack, &name)))).await.unwrap_or(false);
    let known = up || !arg_str(&args, "cursor").trim().is_empty();
    reply(&args, &revisions_of(out, &asked, known))
}

/// `asked` (`stack/service`, a service's bare name, or a stack) is in `stack`.
fn is_of(stack: &stacks::Stack, asked: &str) -> bool {
    let named = |name: &str| stack.name == name || stack.project == name;
    let has = |service: &str| stack.services.iter().any(|s| s == service);
    asked.split_once('/').map_or_else(|| named(asked) || has(asked), |(name, service)| named(name) && has(service))
}

/// The rows of `asked` alone: `stack/service`, a service's bare name, or a stack. None at all and
/// not `known` as something that is up: there is no such service.
fn revisions_of(mut out: Value, asked: &str, known: bool) -> Value {
    let service = asked.split_once('/').map_or(asked, |(_, service)| service);
    if let Some(rows) = out.get_mut("items").and_then(Value::as_array_mut) {
        rows.retain(|row| row["project"] == asked || row["row_project"] == asked || row["services"].as_array().is_some_and(|all| all.iter().any(|s| s == service)));
        if rows.is_empty() && !known && out["next_cursor"].is_null() {
            return agent_reads::failed(&format!("This chat has no stack or service '{asked}'. Name it like shop/api."), "not_found");
        }
    }
    out
}

/// What `sandbox_models` does; all but `list` name a model.
const MODEL_ACTIONS: [&str; 4] = ["list", "download", "start", "stop"];

/// `sandbox_models(action, model)`: only a download asks, of a model or of NVIDIA's libraries, and
/// `models::agent` shows that card itself, with the file's size and license or NVIDIA's terms.
async fn sandbox_models(args: Value, who: Value) -> Value {
    if let Err(no) = changer(&args, &who) {
        return reply(&args, &no);
    }
    let (action, model) = (arg_str(&args, "action").trim().to_string(), arg_str(&args, "model").trim().to_string());
    if !MODEL_ACTIONS.contains(&action.as_str()) {
        return reply(&args, &agent_reads::failed(&format!("Unknown action {action:?}; use one of {}.", MODEL_ACTIONS.join(", ")), "bad_request"));
    }
    if action != "list" && model.is_empty() {
        return reply(&args, &agent_reads::failed(&format!("model is required to {action} one; action='list' names them."), "bad_request"));
    }
    reply(&args, &super::models::agent(json!({"action": action, "model": model}), who).await)
}

// ── a job in a stack, a cluster's port, templates, connections, a saved container ──────────

/// `sandbox_stack_job(stack, service, command, start_needed, job, cancel)`: a one-off job beside
/// the stack asks; with `job` (the id its answer gave) its result, or its end with `cancel`.
async fn sandbox_stack_job(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let text = |key: &str| arg_str(&args, key).trim().to_string();
    let (stack, service, command, job) = (text("stack"), text("service"), text("command"), text("job"));
    if stack.is_empty() || (job.is_empty() && service.is_empty()) {
        return reply(&args, &agent_reads::failed("stack and service are required; to follow a job: stack and job.", "bad_request"));
    }
    if !job.is_empty() {
        let action = if arg_bool(&args, "cancel") { "cancel" } else { "result" };
        return reply(&args, &super::stack_jobs::agent(json!({"action": action, "project": stack, "job": job}), who).await);
    }
    let why = checked(&who, &format!("Run a job in {stack}/{service}"), &command).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let asked = json!({"action": "run", "project": stack, "service": service, "command": command, "start_needed": arg_bool(&args, "start_needed")});
    let out = super::stack_jobs::agent(asked, who).await;
    noted(&me.chat, &format!("{stack}/{service}"), super::events::Kind::Lifecycle, "job", &out);
    reply(&args, &out)
}

/// `web`, `shop/web` or a whole `namespace/Kind/name`, as `cluster_options` names a port.
fn port_target(service: &str, port: u64) -> String {
    match service.split('/').count() {
        1 => format!("default/Service/{service}:{port}"),
        2 => format!("{}:{port}", service.replacen('/', "/Service/", 1)),
        _ => format!("{service}:{port}"),
    }
}

/// `sandbox_k8s_port(service, port, close=false)`: a port of the chat's own cluster on this PC's
/// loopback. Opening asks; closing never does.
async fn sandbox_k8s_port(args: Value, who: Value) -> Value {
    let (service, port) = (arg_str(&args, "service").trim().to_string(), args.get("port").and_then(Value::as_u64).unwrap_or(0));
    let close = arg_bool(&args, "close");
    let mine = if close || service.is_empty() || !(1..=65_535).contains(&port) {
        own_cluster(&args, &who)
    } else {
        on_my_cluster(&args, &who, &format!("Open port {port} of the cluster's {service} on this PC")).await
    };
    if let Err(no) = mine {
        return reply(&args, &no);
    }
    if service.is_empty() || !(1..=65_535).contains(&port) {
        return reply(&args, &agent_reads::failed("service is required, and port from 1 to 65535.", "bad_request"));
    }
    let asked = json!({"action": if close { "close" } else { "open" }, "target": port_target(&service, port)});
    reply(&args, &super::cluster_options::agent(asked, who).await)
}

/// `sandbox_template(name="")`: without a name the templates (no card); with one this chat's
/// sandbox starts from it. Saving, sharing and deleting them is the person's.
async fn sandbox_template(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let name = arg_str(&args, "name").trim().to_string();
    if name.is_empty() {
        return reply(&args, &super::templates::agent(json!({"action": "list"}), who).await);
    }
    let why = approved(&who, &format!("Start this sandbox from the template {name}"), "Its files and tools are put into this chat's sandbox.").await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let out = super::templates::agent(json!({"action": "use", "name": name}), who).await;
    noted(&me.chat, &name, super::events::Kind::Lifecycle, "template", &out);
    reply(&args, &out)
}

/// `sandbox_connections(cursor="")`: where this chat's sandbox connected to. A read, no card.
async fn sandbox_connections(args: Value, who: Value) -> Value {
    if let Err(no) = changer(&args, &who) {
        return reply(&args, &no);
    }
    reply(&args, &super::net_log::agent(json!({"cursor": arg_str(&args, "cursor")}), who).await)
}

/// `sandbox_image_save(name, tag)`: a container of this chat as an image of its own.
async fn sandbox_image_save(args: Value, who: Value) -> Value {
    let (name, tag) = (arg_str(&args, "name"), arg_str(&args, "tag").trim().to_string());
    let check = if tag.is_empty() { "tag is required, like shop/api:fixed.".to_string() } else { String::new() };
    let card = (format!("Save {name} as the image {tag}"), "Every file in it is saved, a key typed into one too. Its volumes are not part of it.".to_string());
    let save = |mut fields: Value, who: Value| {
        fields["action"] = json!("save_image");
        super::container_life::agent(fields, who)
    };
    container_tool(args, who, "save as image", check, card, save).await
}

/// `sandbox_stack_logs(name, service="", lines=200)`: a read, no card.
async fn sandbox_stack_logs(args: Value, who: Value) -> Value {
    stack_tool(args, who, None, false, |ctx, a| {
        let lines = a.get("lines").and_then(Value::as_u64).map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX));
        stacks::stack_logs(ctx, &arg_str(a, "name"), &arg_str(a, "service"), lines)
    })
    .await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    const A_CHAT: &str = "b2e65e88-tools-test-chat";

    #[test]
    fn a_tools_failure_tells_diagnose_its_reason_and_its_fix() {
        use super::super::events::{store, Kind, Reader};
        let chat = "noted-why-chat";
        let diagnose = |service: &str| store().diagnose(Reader::Ui, chat, chat, service).unwrap();
        let cases = [
            ("why-up", Kind::Lifecycle, "up", "Error: rootlessport listen tcp 0.0.0.0:8080: bind: address already in use", "port_in_use", "Free the port"),
            ("why-build", Kind::Build, "build", "Error: committing container: write: no space left on device", "disk", "Free sandbox space"),
            ("why-pull", Kind::Lifecycle, "up", "Error: initializing source docker://acme/private:1: manifest unknown", "image_access", "Check the image name"),
            ("why-vm", Kind::Lifecycle, "start", "Cannot connect to Podman. Please verify your connection", "engine_unavailable", "Start the sandbox engine"),
        ];
        for (service, kind, action, error, reason, fix) in cases {
            super::noted(chat, service, kind, action, &json!({"ok": false, "error": error}));
            let d = diagnose(service);
            assert_eq!((d["state"].as_str(), d["reason"].as_str()), (Some("failed"), Some(reason)), "{d}");
            assert!(d["next_actions"][0].as_str().unwrap().starts_with(fix), "{d}");
        }
        // A stop someone asked for is no failure.
        super::noted(chat, "why-stop", Kind::Lifecycle, "stop", &json!({"ok": true}));
        assert_eq!(diagnose("why-stop")["state"], "ok");
    }

    #[test]
    fn job_cancel_takes_the_id_forms_job_status_takes() {
        assert_eq!(super::job_number(&json!(4)), Some(4));
        assert_eq!(super::job_number(&json!("4")), Some(4), "sandbox_job_status takes \"4\"; cancel refused it");
        assert_eq!(super::job_number(&json!(" 12 ")), Some(12));
        assert_eq!(super::job_number(&json!("uidata-1797")), None);
        assert_eq!(super::job_number(&json!(-1)), None);
    }

    /// A function's text in `source`, from its head to its closing brace.
    fn body<'a>(source: &'a str, head: &str) -> &'a str {
        let from = &source[source.find(head).unwrap_or_else(|| panic!("no {head}"))..];
        &from[..from.find("\n}\n").expect("the function's end")]
    }

    #[test]
    fn launch_look_and_open_answer_open_ports() {
        let source = include_str!("tools.rs");
        for head in ["async fn sandbox_launch(", "async fn sandbox_look(", "async fn sandbox_open("] {
            assert!(body(source, head).contains("launchers::answer_with_open_ports(&chat(&who), out)"), "{head} names no open_ports");
        }
    }

    /// The nine tools of stacks, Kubernetes files and the cluster, with their feature.
    const CONTAINER_TOOLS: [&str; 9] = [
        "sandbox_stack_up", "sandbox_stack_down", "sandbox_stack_logs", "sandbox_kube_apply", "sandbox_kube_delete",
        "sandbox_k8s_start", "sandbox_k8s", "sandbox_k8s_load", "sandbox_k8s_stop",
    ];

    #[tokio::test]
    async fn stacks_kube_files_and_the_cluster_reach_their_handlers_on_every_os() {
        use crate::sandbox::vm;
        // Each of the nine is gated by its feature, and the gate lets it through to its handler
        // on every OS: Linux runs its containers in Ducky's Lima VM like the Mac.
        for name in CONTAINER_TOOLS {
            let what = super::feature_of(name).unwrap_or_else(|| panic!("{name} has no feature"));
            let gate = super::later(&json!({}), what);
            assert!(gate.is_none(), "{name}: refused before its handler: {gate:?}");
            assert_eq!(vm::not_in_this_version(what), None, "{name} is in this version");
        }
        // The OS choice is offered, and a known one reaches the Allow card (no window in tests).
        let answer = said(super::sandbox_os(json!({"os": "ubuntu"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!((&answer["ok"], &answer["error"]), (&json!(false), &json!(super::NO_CARD)), "{answer}");
        assert!(super::os_choices().iter().any(|os| os["id"] == "ubuntu"));
        assert_eq!(super::os_choice("pc").unwrap().0, "", "back to this PC stays");
        // In each gated entry point the gate comes right after the caller check (a spoofed
        // conv_id stays `untrusted_caller`) and before a folder, the card and any job.
        let tools = include_str!("tools.rs");
        for (head, caller) in [("async fn kube(", "changer("), ("async fn stack_tool(", "changer("), ("async fn sandbox_k8s_start(", "cluster_owner("), ("fn own_cluster(", "cluster_owner(")] {
            let text = body(tools, head);
            let gate = text.find("later(").or_else(|| text.find("refusal_here(")).or_else(|| text.find("not_in_this_version(")).unwrap_or_else(|| panic!("{head} is not gated"));
            assert!(text.find(caller).unwrap() < gate, "{head}: the caller is checked first");
            for after in ["sandbox_dir(", "approved(", "spawn_blocking(", "has_cluster(", "production_for("] {
                assert!(gate < text.find(after).unwrap_or(usize::MAX), "{head}: the gate comes before {after}");
            }
        }
        // Nothing is left out of this version.
        let left: Vec<&str> = vm::ALL_LATER.into_iter().filter_map(vm::not_in_this_version).collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn agents_are_offered_the_stack_kube_and_cluster_tools_again() {
        // Each is a real tool (a typo here would pass unnoticed), in the table and the contract,
        // and offered: its feature is in this version.
        for name in CONTAINER_TOOLS {
            assert!(super::tools().contains_key(name) && crate::tools::CONTRACT.contains_key(name), "{name}");
            assert!(super::feature_of(name).is_some() && super::offered(name), "{name}");
        }
        for name in crate::mcp::catalog::ENGINE_TOOLS {
            assert!(super::offered(name), "{name}");
        }
        // The list agents read: the whole contract.
        let rows = crate::tools::offered();
        let names: Vec<&str> = rows.iter().filter_map(|row| row["name"].as_str()).collect();
        assert_eq!(names.len(), crate::tools::CONTRACT.len());
        for name in CONTAINER_TOOLS.iter().chain(&["sandbox_run", "sandbox_image_build", "sandbox_os", "sandbox_open", "sandbox_limits"]) {
            assert!(names.contains(name), "{name} is offered");
        }
        let listed: Vec<String> = crate::tools::catalog().iter().filter_map(|row| row["name"].as_str().map(String::from)).collect();
        assert!(CONTAINER_TOOLS.iter().all(|name| listed.iter().any(|l| l == name)), "{listed:?}");
        // Each with its contract's own description and schema, never a "not in this version" one.
        for name in CONTAINER_TOOLS {
            let row = rows.iter().find(|row| row["name"] == name).unwrap();
            assert_eq!(row["description"], crate::tools::CONTRACT[name]["description"], "{name}");
            assert_eq!(row["inputSchema"], crate::tools::CONTRACT[name]["input"], "{name}");
            assert!(!row["description"].as_str().unwrap_or_default().contains("not in this version"), "{name}");
        }
        // sandbox_os names the Linux choices and the way back, as its contract does.
        let os = rows.iter().find(|row| row["name"] == "sandbox_os").expect("sandbox_os");
        let text = os["description"].as_str().unwrap();
        assert!(text.contains("os='pc'") && text.contains("ubuntu") && !text.contains("not in this version"), "{text}");
        assert_eq!(os["description"], crate::tools::CONTRACT["sandbox_os"]["description"]);
        assert_eq!(os["inputSchema"], crate::tools::CONTRACT["sandbox_os"]["input"]);
        // Every other row is the contract's own.
        let run = rows.iter().find(|row| row["name"] == "sandbox_run").unwrap();
        assert_eq!(run["description"], crate::tools::CONTRACT["sandbox_run"]["description"]);
        // The lists agents and the person read are built from that one function, never the contract directly.
        for (file, source) in [("mcp/dispatch.rs", include_str!("../mcp/dispatch.rs")), ("mcp/plugin_gate.rs", include_str!("../mcp/plugin_gate.rs")), ("port_mcp/mod.rs", include_str!("../port_mcp/mod.rs"))] {
            let code = source.split("\nmod tests").next().unwrap();
            assert!(code.contains("crate::tools::offered()"), "{file}");
            assert!(!code.contains("CONTRACT.iter()") && !code.contains("CONTRACT.keys()"), "{file} lists from the contract itself");
        }
    }

    #[test]
    fn a_finished_build_refreshes_the_image_listing() {
        let source = include_str!("tools.rs");
        let body_of = |start: &str| {
            let body = &source[source.find(start).unwrap()..];
            &body[..body.find("\n}\n").unwrap()]
        };
        assert!(body_of("async fn sandbox_image_build(").contains("image_build_now(&me, &asked)"));
        let body = body_of("fn image_build_now(");
        let built = body.find("builds::image_build(").unwrap();
        assert!(body[built..].contains("super::inventory::image_ran_by(image, &me.chat)"), "the listing looks again after the build");
    }

    #[test]
    fn sandbox_run_hands_image_and_trace_to_the_dispatcher() {
        let fields = super::run_fields(&json!({"command": "cat /etc/os-release", "image": "busybox", "trace": true}));
        assert_eq!((&fields["image"], &fields["trace"], &fields["command"]), (&json!("busybox"), &json!(true), &json!("cat /etc/os-release")));
        let plain = super::run_fields(&json!({"command": "ls"}));
        assert_eq!((&plain["image"], &plain["trace"], &plain["shell"], &plain["background"]), (&json!(""), &json!(false), &json!(""), &json!(false)));
        assert_eq!(super::run_fields(&json!({"command": "ls", "shell": "bash"}))["shell"], "bash", "asked for by name");
        // The tool sends exactly these; nothing is built beside them.
        let tools = include_str!("tools.rs");
        assert!(body(tools, "async fn sandbox_run(").contains("forward(&who, \"run\", run_fields(&args))"));
        // Every field the dispatcher's `run` reads is one the tool sends: none can drift away.
        let dispatch = include_str!("dispatch.rs");
        let run = [body(dispatch, "fn run<'a>("), body(dispatch, "async fn run_now(")].concat();
        let read: Vec<&str> = run.split("args, \"").skip(1).filter_map(|rest| rest.split('"').next()).collect();
        assert!(read.contains(&"image") && read.contains(&"trace") && read.contains(&"command"), "{read:?}");
        for name in read {
            assert!(fields.get(name).is_some(), "the dispatcher reads `{name}`, sandbox_run does not send it");
        }
        // With an image the command goes to the image run and never falls through to a host shell.
        let image = run.find("return Box::pin(super::image_run(api, conv_id, args))").expect("the image run");
        assert!(image < run.find("run_now(api, conv_id, args)").expect("the host run"));
    }

    #[test]
    fn every_argument_of_a_sandbox_tools_schema_is_read_by_the_tool() {
        let tools = include_str!("tools.rs");
        for name in [
            "sandbox_open", "sandbox_fetch", "sandbox_clone", "sandbox_worktree", "sandbox_setup", "sandbox_run", "sandbox_output",
            "sandbox_launch", "sandbox_look", "sandbox_http", "sandbox_mcp", "sandbox_stop", "sandbox_clear",
        ] {
            let mut text = body(tools, &format!("async fn {name}(")).to_string();
            if name == "sandbox_run" {
                text.push_str(body(tools, "fn run_fields("));
            }
            let schema = crate::tools::CONTRACT[name]["input"]["properties"].as_object().cloned().unwrap_or_default();
            for arg in schema.keys().filter(|arg| *arg != "pretty") {
                assert!(text.contains(&format!("\"{arg}\"")), "{name} never reads its argument `{arg}`");
            }
        }
    }

    #[test]
    fn the_build_and_kube_tools_are_listed() {
        let tools = super::tools();
        for name in ["sandbox_image_build", "sandbox_kube_apply", "sandbox_kube_delete"] {
            assert!(tools.contains_key(name), "{name}");
        }
    }

    #[tokio::test]
    async fn a_build_outside_the_sandbox_is_refused() {
        let tools = super::tools();
        let outside = std::env::temp_dir().to_string_lossy().into_owned();
        let out = said(tools["sandbox_image_build"](json!({"context": outside, "tag": "api:1"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!(out["ok"], false);
        assert!(out["error"].as_str().unwrap().contains("outside this chat's sandbox"), "{out}");
        let spoofed = said(tools["sandbox_image_build"](json!({"context": "work/api", "tag": "api:1", "conv_id": "other"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!(spoofed["code"], "untrusted_caller");
        assert_eq!(said(tools["sandbox_kube_delete"](json!({"file": "a.yaml"}), json!({})).await)["code"], "no_chat");
        assert!(super::bases_ok(&["user:token@registry.example/app:1".into()]).is_err());
        assert!(super::bases_ok(&["node:22".into(), "ghcr.io/org/app@sha256:ab".into()]).is_ok());
    }

    #[tokio::test]
    async fn a_secret_value_in_a_build_call_is_refused() {
        let tools = super::tools();
        for secrets in [json!(["npm=abc"]), json!(["npm", "id=npm,src=/x"]), json!([""]), json!([{"npm": "abc"}]), json!("npm=abc")] {
            let out = said(tools["sandbox_image_build"](json!({"context": "work/api", "tag": "api:1", "secrets": secrets}), json!({"conv_id": A_CHAT})).await);
            assert_eq!((&out["ok"], out["error"].as_str()), (&json!(false), Some(super::SECRET_NAMES_ONLY)), "{out}");
            assert!(!out.to_string().contains("abc"), "the value is not repeated: {out}");
        }
        let ok = json!({"secrets": ["npm", "PIP_TOKEN"], "ssh": true, "cache_repo": "ghcr.io/me/cache", "platforms": ["linux/arm64"]});
        assert_eq!(super::build_names_ok(&ok), Ok(()));
        assert_eq!(super::build_names_ok(&json!({"secrets": null})), Ok(()));
        for bad in [json!({"ssh": "-----BEGIN"}), json!({"cache_repo": "me:pw@ghcr.io/me/cache"}), json!({"platforms": "linux/arm64"})] {
            assert!(super::build_names_ok(&bad).is_err(), "{bad}");
        }
        // The person reads on the card which saved secrets the build gets.
        let detail = super::build_detail(&ok, "api:1");
        assert!(detail.contains("npm, PIP_TOKEN") && detail.contains("SSH key"), "{detail}");
        assert_eq!(super::build_detail(&json!({}), "api:1"), "tag api:1");
    }

    #[test]
    fn a_stack_call_that_never_ends_answers_in_its_cap_and_frees_the_next_call() {
        use std::time::{Duration, Instant};
        let chat = format!("chat-stuck-stack-{}", std::process::id());
        let (release, stuck) = std::sync::mpsc::channel::<()>();
        let began = Instant::now();
        let out = super::capped_stack_call(&chat, "", Duration::from_millis(200), move || {
            let _ = stuck.recv(); // a wake that never comes back, until the test lets it go
            json!({"ok": true})
        });
        assert!(began.elapsed() < Duration::from_secs(5), "answered in the cap");
        assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("busy")), "{out}");
        // The same chat's retry answers at once and starts nothing.
        let again = super::capped_stack_call(&chat, "", Duration::from_secs(30), || panic!("a second wake started"));
        assert_eq!(again["code"], "busy");
        // Another chat's call (a sandbox_open, a stack) never waits on that job.
        let other = super::capped_stack_call(&format!("{chat}-other"), "", Duration::from_secs(5), || json!({"ok": true, "opened": true}));
        assert_eq!(other["opened"], true);
        // When the stuck work ends, the chat's next call runs.
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let next = super::capped_stack_call(&chat, "", Duration::from_secs(5), || json!({"ok": true, "ran": true}));
            if next["ran"] == true {
                break;
            }
            assert!(Instant::now() < deadline, "the chat stayed busy after its work ended: {next}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// An apply held past its cap by the test, then let go with `answer`; the chat's calls
    /// answer `busy` until that work has ended.
    fn outlasting_apply(chat: &str, revision: &str, answer: serde_json::Value) {
        use std::time::{Duration, Instant};
        let (release, held) = std::sync::mpsc::channel::<()>();
        let out = super::capped_stack_call(chat, revision, Duration::from_millis(100), move || {
            let _ = held.recv();
            answer
        });
        assert_eq!(out["code"], "busy", "{out}");
        assert_eq!(super::capped_stack_call(chat, revision, Duration::from_secs(5), || panic!("a second apply started"))["code"], "busy");
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while super::STACKS_IN_FLIGHT.lock().unwrap().iter().any(|c| c == chat) {
            assert!(Instant::now() < deadline, "the apply never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// What `sandbox_stack_up(revision)` would answer when run again now: its own apply
    /// moved the generations the preview was pinned to.
    fn stale_now() -> serde_json::Value {
        super::agent_reads::failed("The service or one next to it changed since the preview; call sandbox_project_preview again.", "preview_stale")
    }

    #[test]
    fn a_retry_after_an_apply_past_its_cap_answers_that_applys_result() {
        use std::time::Duration;
        let chat = format!("chat-late-ok-{}", std::process::id());
        outlasting_apply(&chat, "rev-1", json!({"ok": true, "stack": "base", "revision": "rev-1"}));
        let retry = super::capped_stack_call(&chat, " rev-1 ", Duration::from_secs(5), stale_now);
        assert_eq!((&retry["ok"], &retry["stack"]), (&json!(true), &json!("base")), "{retry}");
        // Answered once: the next call with it runs as asked.
        assert_eq!(super::capped_stack_call(&chat, "rev-1", Duration::from_secs(5), stale_now)["code"], "preview_stale");
        // Another chat never gets it.
        let other = format!("{chat}-other");
        outlasting_apply(&chat, "rev-2", json!({"ok": true}));
        assert_eq!(super::capped_stack_call(&other, "rev-2", Duration::from_secs(5), stale_now)["code"], "preview_stale");
        assert_eq!(super::capped_stack_call(&chat, "rev-2", Duration::from_secs(5), stale_now)["ok"], true);
    }

    #[test]
    fn a_down_past_its_cap_goes_on_and_the_next_call_hears_how_it_ended() {
        use std::time::{Duration, Instant};
        let chat = format!("chat-late-down-{}", std::process::id());
        let (release, held) = std::sync::mpsc::channel::<()>();
        let out = super::capped_stack_down(&chat, "shop", || true, Duration::from_millis(100), move || {
            let _ = held.recv();
            json!({"ok": true, "stack": "shop", "kept_volumes": ["data"]})
        });
        assert_eq!(out["code"], "busy", "only slow, never failed: {out}");
        assert!(out["error"].as_str().unwrap().contains("goes on by itself. Call sandbox_stack_down again"), "{out}");
        // While it runs nothing of this chat's stacks starts beside it, a new up included.
        assert_eq!(super::capped_stack_down(&chat, "shop", || true, Duration::from_secs(5), || panic!("a second down started"))["code"], "busy");
        assert_eq!(super::capped_stack_call(&chat, "rev-9", Duration::from_secs(5), || panic!("an up beside the down"))["code"], "busy");
        release.send(()).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while super::STACKS_IN_FLIGHT.lock().unwrap().contains(&chat) {
            assert!(Instant::now() < end, "the down never ended");
            std::thread::sleep(Duration::from_millis(10));
        }
        let ran = || json!({"ok": true, "ran": true});
        let heard = super::capped_stack_down(&chat, "shop", || false, Duration::from_secs(5), || panic!("it is down already"));
        assert_eq!(heard["kept_volumes"], json!(["data"]), "{heard}");
        assert_eq!(super::capped_stack_down(&chat, "shop", || false, Duration::from_secs(5), ran)["ran"], true, "told once");
        // Up again since: that one is taken down, the old answer is not about it.
        outlasting_apply(&chat, "down shop", json!({"ok": true}));
        assert_eq!(super::capped_stack_down(&chat, "shop", || true, Duration::from_secs(5), ran)["ran"], true);
        // One that failed is still up: its reason is heard, not lost.
        outlasting_apply(&chat, "down shop", super::agent_reads::failed("docker-compose down failed: no route", "down_failed"));
        assert_eq!(super::capped_stack_down(&chat, "shop", || true, Duration::from_secs(5), ran)["code"], "down_failed");
    }

    #[test]
    fn a_retry_after_a_failed_apply_past_its_cap_answers_its_error() {
        use std::time::Duration;
        let chat = format!("chat-late-fail-{}", std::process::id());
        outlasting_apply(&chat, "rev-f", super::agent_reads::failed("docker-compose up failed: no space left", "up_failed"));
        let retry = super::capped_stack_call(&chat, "rev-f", Duration::from_secs(5), stale_now);
        assert_eq!((&retry["ok"], &retry["code"]), (&json!(false), &json!("up_failed")), "{retry}");
        assert!(retry["error"].as_str().unwrap_or_default().contains("no space left"), "{retry}");
    }

    /// A check (no revision) that takes longer than the cap every time: its answer is kept for
    /// the retry, so the stack comes up instead of being checked over and over. Seen on slow
    /// Intel Macs with the stack already running: 100 s of checking, thrown away, begun again.
    #[test]
    fn a_retry_after_a_check_past_its_cap_answers_that_checks_result() {
        use crate::sandbox::vm::stacks::asked_key;
        use std::time::Duration;
        let sandbox = std::env::temp_dir().join(format!("ducky-late-check-{}", crate::api::uuid4()));
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        let file = sandbox.join("work/compose.yaml");
        std::fs::write(&file, "services: {web: {image: a}}").unwrap();
        let sandbox = crate::sandbox::paths::resolved(&sandbox);
        let key = |name: &str| asked_key(&sandbox, "work/compose.yaml", name, "");
        let chat = format!("chat-late-check-{}", std::process::id());
        let until = super::agent_reads::now_ms() + 60_000;
        let checked = json!({"ok": true, "revision": "rev-c", "expires_ms": until});
        let ran = || json!({"ok": true, "ran": true});

        outlasting_apply(&chat, &key("shop"), checked.clone());
        let retry = super::capped_stack_call(&chat, &key("shop"), Duration::from_secs(5), || panic!("the check began again"));
        assert_eq!(retry["revision"], "rev-c", "{retry}");
        assert_eq!(super::capped_stack_call(&chat, &key("shop"), Duration::from_secs(5), ran)["ran"], true, "answered once");

        // Another stack's name, or a file changed since, is another question.
        outlasting_apply(&chat, &key("shop"), checked);
        assert_eq!(super::capped_stack_call(&chat, &key("blog"), Duration::from_secs(5), ran)["ran"], true);
        std::fs::write(&file, "services: {web: {image: b}}").unwrap();
        assert_eq!(super::capped_stack_call(&chat, &key("shop"), Duration::from_secs(5), ran)["ran"], true);

        // A preview that ran out while nobody asked is never handed over.
        outlasting_apply(&chat, &key("shop"), json!({"ok": true, "revision": "old", "expires_ms": 1}));
        assert_eq!(super::capped_stack_call(&chat, &key("shop"), Duration::from_secs(5), ran)["ran"], true);

        // An apply asks by its revision; a file that isn't there keeps nothing.
        assert_eq!(asked_key(&sandbox, "work/compose.yaml", "shop", " rev-1 "), "rev-1");
        assert_eq!(asked_key(&sandbox, "work/none.yaml", "shop", ""), "");
        assert_eq!(asked_key(&sandbox, "../compose.yaml", "shop", ""), "");
        let _ = std::fs::remove_dir_all(&sandbox);
    }

    #[test]
    fn an_apply_in_its_cap_keeps_nothing_and_another_change_still_makes_a_preview_stale() {
        use crate::sandbox::inventory::{Inventory, Probe, Row};
        use crate::sandbox::vm::EngineState;
        use std::sync::{Arc, Mutex};
        use std::time::Duration;
        struct Listing(Mutex<Vec<Row>>);
        impl Probe for Listing {
            fn state(&self) -> EngineState {
                EngineState::Ready
            }
            fn list(&self, _kind: &str) -> Result<Vec<Row>, String> {
                Ok(self.0.lock().unwrap().clone())
            }
        }
        let chat = format!("chat-late-other-{}", std::process::id());
        let row = |id: &str, name: &str| Row { id: id.into(), kind: "service".into(), name: name.into(), owner_chat: chat.clone(), state: "running".into(), detail: "{}".into() };
        let listing = Arc::new(Listing(Mutex::new(vec![row("w", "web")])));
        let inv = Inventory::new(listing.clone(), &["service"], Arc::new(|| 1_000u64));
        inv.refresh("service");
        let feed = Arc::new(super::InventoryFeed(inv.clone()));
        let me = super::agent_reads::Caller { chat: chat.clone(), project: "P".into() };
        let held = Arc::new(super::agent_actions::Previews::default());
        let base = super::agent_actions::preview(feed.as_ref(), &me, &held, "base", "", &["work/compose.yaml".to_string()], 1_000);
        let base = base["revision"].as_str().unwrap_or_else(|| panic!("{base}")).to_string();
        // The base apply outlasts its cap and makes its own service, which moves every
        // preview's neighbours, its own included.
        outlasting_apply(&chat, &base, json!({"ok": true, "stack": "base"}));
        listing.0.lock().unwrap().push(row("b", "base"));
        inv.refresh("service");
        let blog = super::agent_actions::preview(feed.as_ref(), &me, &held, "blog", "", &["work/blog.yaml".to_string()], 1_001);
        let blog = blog["revision"].as_str().unwrap_or_else(|| panic!("{blog}")).to_string();
        // Someone else's change after the blog preview.
        listing.0.lock().unwrap().push(row("x", "api"));
        inv.refresh("service");
        let apply = |revision: String| {
            let (feed, me, held) = (feed.clone(), me.clone(), held.clone());
            move || super::agent_actions::preflight(feed.as_ref(), &me, &held, &revision, "create", 1_002).map_or_else(|no| no, |_| json!({"ok": true}))
        };
        // The base retry answers its own apply; the blog revision is stale for a reason of
        // its own and says so.
        assert_eq!(super::capped_stack_call(&chat, &base, Duration::from_secs(5), apply(base.clone()))["ok"], true);
        assert_eq!(super::capped_stack_call(&chat, &blog, Duration::from_secs(5), apply(blog.clone()))["code"], "preview_stale");
        // An apply that ended in its cap leaves nothing behind for a later call.
        assert_eq!(super::capped_stack_call(&chat, "rev-quick", Duration::from_secs(5), || json!({"ok": true}))["ok"], true);
        assert_eq!(super::capped_stack_call(&chat, "rev-quick", Duration::from_secs(5), stale_now)["code"], "preview_stale");
    }

    #[test]
    fn the_stack_tools_are_listed() {
        let tools = super::tools();
        for name in ["sandbox_stack_up", "sandbox_stack_down", "sandbox_stack_logs"] {
            assert!(tools.contains_key(name), "{name}");
        }
    }

    #[tokio::test]
    async fn a_stack_tool_refuses_a_spoofed_conv_id() {
        let tools = super::tools();
        for name in ["sandbox_stack_up", "sandbox_stack_down", "sandbox_stack_logs"] {
            let out = said(tools[name](json!({"name": "shop", "file": "work/compose.yaml", "conv_id": "other"}), json!({"conv_id": A_CHAT})).await);
            assert_eq!(out["code"], "untrusted_caller", "{name}: {out}");
            assert!(!out.to_string().contains("other"), "{name}");
        }
    }

    #[test]
    fn sandbox_os_is_listed() {
        assert!(super::tools().contains_key("sandbox_os"));
    }

    #[tokio::test]
    async fn sandbox_os_reads_without_a_card() {
        // No window in tests: a card would refuse, so an ok answer means none was shown.
        let out = said(super::tools()["sandbox_os"](json!({}), json!({"conv_id": A_CHAT})).await);
        assert_eq!(out["ok"], true, "{out}");
        assert!(out["os"].is_string());
        assert!(out["choices"].as_array().is_some_and(|all| all.iter().any(|os| os["id"] == "ubuntu")), "{out}");
    }

    #[tokio::test]
    async fn sandbox_os_refuses_a_spoofed_conv_id() {
        let out = said(super::tools()["sandbox_os"](json!({"os": "ubuntu", "conv_id": "other"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!(out["code"], "untrusted_caller", "{out}");
    }

    #[tokio::test]
    async fn sandbox_os_refuses_an_unknown_os_with_the_choices() {
        let out = said(super::tools()["sandbox_os"](json!({"os": "windows95"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("bad_request")), "{out}");
        assert!(out["error"].as_str().unwrap().contains("ubuntu") && out["choices"].is_array(), "{out}");
        assert_eq!(super::os_choice("pc").unwrap().0, "");
        assert_eq!(super::os_choice("").unwrap().0, "", "\"\" is this PC, not Debian");
    }

    #[tokio::test]
    async fn another_chats_container_is_not_found_before_any_card() {
        let tools = super::tools();
        let calls = [
            ("sandbox_copy_in", json!({"name": "other-chat/db", "path": "work/app.conf", "target": "/etc/app.conf"})),
            ("sandbox_publish", json!({"name": "other-chat/db", "port": 5432})),
            ("sandbox_debug", json!({"name": "other-chat/db", "command": "ps aux"})),
        ];
        for (name, args) in calls {
            // Not NO_CARD: no window in tests, so a card would have answered that.
            let out = said(tools[name](args.clone(), json!({"conv_id": A_CHAT})).await);
            assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("not_found")), "{name}: {out}");
            let mut spoofed = args.clone();
            spoofed["conv_id"] = json!("other-chat");
            assert_eq!(said(tools[name](spoofed, json!({"conv_id": A_CHAT})).await)["code"], "untrusted_caller", "{name}");
            assert_eq!(said(tools[name](args, json!({})).await)["code"], "no_chat", "{name}");
        }
        // A file outside the sandbox is never copied in.
        for path in ["../../../secrets.txt", "/etc/passwd", ""] {
            assert!(!super::outside_sandbox(A_CHAT, path).is_empty(), "{path}");
        }
        // Elsewhere `C:` is a plain folder name inside the sandbox.
        #[cfg(windows)]
        assert!(!super::outside_sandbox(A_CHAT, "C:/Windows/win.ini").is_empty());
    }

    #[tokio::test]
    async fn an_unknown_report_kind_is_refused_with_the_four_choices() {
        let tools = super::tools();
        let who = json!({"conv_id": A_CHAT});
        let out = said(tools["sandbox_image_report"](json!({"image": "alpine:3.10", "kind": "licenses"}), who.clone()).await);
        assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("bad_request")), "{out}");
        for kind in ["vulnerabilities", "sbom", "signature", "base"] {
            assert!(out["error"].as_str().unwrap().contains(kind), "{out}");
        }
        for (name, args) in [("sandbox_image_report", json!({"kind": "sbom"})), ("sandbox_image_search", json!({"query": " "}))] {
            assert_eq!(said(tools[name](args, who.clone()).await)["code"], "bad_request", "{name}");
            assert_eq!(said(tools[name](json!({"conv_id": "other"}), who.clone()).await)["code"], "untrusted_caller", "{name}");
            assert_eq!(said(tools[name](json!({}), json!({})).await)["code"], "no_chat", "{name}");
        }
    }

    #[tokio::test]
    async fn watch_revisions_and_models_refuse_before_their_feature_runs() {
        let tools = super::tools();
        let who = json!({"conv_id": A_CHAT});
        for (name, bad) in [
            ("sandbox_stack_watch", json!({"on": true})),
            ("sandbox_stack_watch", json!({"name": "shop", "on": "yes"})),
            ("sandbox_revisions", json!({"service": ""})),
            ("sandbox_models", json!({"action": "delete", "model": "x"})),
            ("sandbox_models", json!({"action": "start"})),
        ] {
            assert_eq!(said(tools[name](bad.clone(), who.clone()).await)["code"], "bad_request", "{name} {bad}");
            assert_eq!(said(tools[name](json!({"conv_id": "other"}), who.clone()).await)["code"], "untrusted_caller", "{name}");
            assert_eq!(said(tools[name](json!({}), json!({})).await)["code"], "no_chat", "{name}");
        }
        // Turning a watch on asks; there is no window in tests, so nothing ran. Off never asks.
        assert_eq!(said(tools["sandbox_stack_watch"](json!({"name": "shop"}), who.clone()).await)["error"], super::NO_CARD);
        assert_ne!(said(tools["sandbox_stack_watch"](json!({"name": "shop", "on": false}), who).await)["error"], super::NO_CARD);
        // The model download's one card is the feature's own.
        assert!(!body(include_str!("tools.rs"), "async fn sandbox_models(").contains("approved("));
    }

    #[tokio::test]
    async fn pause_resume_kill_and_rename_ask_first_and_a_rename_needs_its_name() {
        let tools = super::tools();
        let who = json!({"conv_id": A_CHAT});
        for action in crate::mcp::catalog::CONTAINER_ACTIONS {
            let good = json!({"name": "api", "action": action, "to": "api-old"});
            // No window in tests: a good call gets as far as the card and nothing runs.
            assert_eq!(said(tools["sandbox_service_action"](good.clone(), who.clone()).await)["error"], super::NO_CARD, "{action}");
            let mut spoofed = good.clone();
            spoofed["conv_id"] = json!("other");
            assert_eq!(said(tools["sandbox_service_action"](spoofed, who.clone()).await)["code"], "untrusted_caller", "{action}");
            assert_eq!(said(tools["sandbox_service_action"](good, json!({})).await)["code"], "no_chat", "{action}");
        }
        let nameless = said(tools["sandbox_service_action"](json!({"name": "api", "action": "rename"}), who).await);
        assert_eq!(nameless["code"], "bad_request", "{nameless}");
    }

    #[test]
    fn a_long_cluster_start_names_what_its_vm_does() {
        let limit = crate::mcp::catalog::sandbox_tool("sandbox_k8s_start").unwrap().timeout_s;
        assert!(super::CLUSTER_START_CAP.as_secs() < limit, "the sentence comes before the caller gives up");
        let still = || super::cluster_on_its_way(&[], "ducky-a");
        let said = super::with_vm_step(still(), Some("Attempting to download the image".into()));
        assert_eq!((&said["ok"], &said["vm_step"]), (&json!(true), &json!("Attempting to download the image")));
        assert!(said["note"].as_str().unwrap().ends_with("The cluster's VM last said: Attempting to download the image."), "{said}");
        assert_eq!(super::with_vm_step(still(), None), still(), "no Lima VM, nothing to add");
    }

    #[test]
    fn a_cluster_start_hands_over_only_what_was_asked() {
        assert_eq!(super::cluster_choice(&json!({})), None);
        assert_eq!(super::cluster_choice(&json!({"version": " ", "nodes": 0})), None);
        assert_eq!(super::cluster_choice(&json!({"version": "1.36", "nodes": 2})), Some(json!({"action": "set", "version": "1.36", "nodes": 2})));
        // A number of nodes no cluster has goes on to the feature, which names the most.
        assert_eq!(super::cluster_choice(&json!({"nodes": -1})), Some(json!({"action": "set", "nodes": -1})));
    }

    #[tokio::test]
    async fn the_five_later_tools_take_a_good_call_and_refuse_a_bad_one() {
        let tools = super::tools();
        let who = json!({"conv_id": A_CHAT});
        // Good calls that change something stop at the card (no window in tests).
        for (name, good) in [("sandbox_stack_job", json!({"stack": "shop", "service": "api", "command": "npm run migrate"})), ("sandbox_template", json!({"name": "web-tools"}))] {
            assert_eq!(said(tools[name](good, who.clone()).await)["error"], super::NO_CARD, "{name}");
        }
        // Reads and following a job show no card.
        for (name, read) in [("sandbox_template", json!({})), ("sandbox_connections", json!({})), ("sandbox_stack_job", json!({"stack": "shop", "job": "none"}))] {
            assert_ne!(said(tools[name](read, who.clone()).await)["error"], super::NO_CARD, "{name}");
        }
        for (name, bad, code) in [
            ("sandbox_stack_job", json!({"stack": "shop"}), "bad_request"),
            ("sandbox_image_save", json!({"name": "other-chat/db", "tag": "db:1"}), "not_found"),
        ] {
            assert_eq!(said(tools[name](bad, who.clone()).await)["code"], code, "{name}");
        }
        // The save goes to the action `container_life::agent` has for it.
        assert!(body(include_str!("container_life.rs"), "pub async fn agent(").contains("\"save_image\" =>"));
        assert!(body(include_str!("tools.rs"), "async fn sandbox_image_save(").contains("json!(\"save_image\")"));
        // What sandbox_run never runs, a job never runs either.
        assert_ne!(said(tools["sandbox_stack_job"](json!({"stack": "shop", "service": "api", "command": "git push origin main"}), who.clone()).await)["error"], super::NO_CARD);
        // A chat without a cluster: its own sentence, before any card.
        let none = said(tools["sandbox_k8s_port"](json!({"service": "web", "port": 80}), who.clone()).await);
        assert_eq!(none["error"], super::cluster::NO_CLUSTER, "{none}");
        for name in ["sandbox_stack_job", "sandbox_k8s_port", "sandbox_template", "sandbox_connections", "sandbox_image_save"] {
            assert_eq!(said(tools[name](json!({"conv_id": "other"}), who.clone()).await)["code"], "untrusted_caller", "{name}");
            assert_eq!(said(tools[name](json!({}), json!({})).await)["code"], "no_chat", "{name}");
        }
    }

    #[test]
    fn a_cluster_port_is_named_in_full() {
        assert_eq!(super::port_target("web", 80), "default/Service/web:80");
        assert_eq!(super::port_target("shop/web", 80), "shop/Service/web:80");
        assert_eq!(super::port_target("shop/Deployment/api", 8080), "shop/Deployment/api:8080");
    }

    #[test]
    fn revisions_are_the_asked_services_own() {
        let row = |id: &str, project: &str, services: &[&str]| json!({"id": id, "project": project, "row_project": format!("ducky-1-{project}"), "services": services});
        let all = json!({"ok": true, "items": [row("r3", "shop", &["api", "db"]), row("r2", "shop", &["db"]), row("r1", "blog", &["web"])], "next_cursor": "r1"});
        let ids = |asked: &str| super::revisions_of(all.clone(), asked, true)["items"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids("shop/api"), ["r3"]);
        assert_eq!(ids("db"), ["r3", "r2"]);
        assert_eq!(ids("shop"), ["r3", "r2"], "a stack's name gives all of its revisions");
        assert!(ids("shop/none").is_empty());
        assert_eq!(ids("ducky-1-shop"), ["r3", "r2"], "the name its rows have");
        let refused = json!({"ok": false, "code": "not_found"});
        assert_eq!(super::revisions_of(refused.clone(), "shop", false), refused);
        // Nothing by that name, and no page left to look at: said, never an empty list.
        let none = json!({"ok": true, "generation": 0, "items": [], "next_cursor": null});
        assert_eq!(super::revisions_of(none.clone(), "other/web", false)["code"], "not_found");
        assert_eq!(super::revisions_of(none.clone(), "shop/web", true), none, "a stack that is up and has no record");
        assert_eq!(super::revisions_of(all.clone(), "other/none", false)["ok"], true, "there are more pages");
        let stack = super::stacks::Stack { chat: A_CHAT.into(), name: "shop".into(), project: "ducky-1-shop".into(), digest: String::new(), file: String::new(), services: vec!["web".into()] };
        for (asked, there) in [("shop", true), ("shop/web", true), ("web", true), ("ducky-1-shop/web", true), ("shop/api", false), ("other/web", false), ("api", false)] {
            assert_eq!(super::is_of(&stack, asked), there, "{asked}");
        }
    }

    #[test]
    fn a_long_report_is_cut_with_its_total() {
        let row = |n: usize| json!({"id": format!("CVE-2026-{n:05}"), "package": "openssl", "severity": if n < 5 { "critical" } else { "low" }});
        let long = json!({"ok": true, "critical": 5, "rows": (0..900).map(row).collect::<Vec<_>>(), "notes": ["runs as root"]});
        let cut = super::cut_report(long, 12_000);
        let kept = cut["rows"].as_array().unwrap();
        assert!(cut.to_string().chars().count() <= 12_000 && kept.len() > 50, "{} rows", kept.len());
        assert_eq!(kept[0], row(0), "the worst first");
        assert_eq!((&cut["total"], &cut["left_out"]), (&json!(900), &json!(900 - kept.len())));
        assert_eq!(cut["notes"], json!(["runs as root"]), "only the longest list is cut");
        // A total the feature counted itself stands; a short report is left alone.
        let counted = super::cut_report(json!({"rows": (0..300).map(row).collect::<Vec<_>>(), "total": 5_000}), 2_000);
        assert_eq!(counted["total"], 5_000);
        let twice = super::cut_report(json!({"findings": (0..30).map(row).collect::<Vec<_>>(), "left_out": 70}), 1_000);
        assert_eq!((&twice["total"], &twice["left_out"]), (&json!(100), &json!(100 - twice["findings"].as_array().unwrap().len())));
        let short = json!({"ok": true, "rows": [row(1)]});
        assert_eq!(super::cut_report(short.clone(), 12_000), short);
    }

    #[test]
    fn the_cluster_tools_are_listed() {
        let tools = super::tools();
        for name in ["sandbox_k8s_start", "sandbox_k8s", "sandbox_k8s_load", "sandbox_k8s_stop"] {
            assert!(tools.contains_key(name), "{name}");
        }
    }

    #[tokio::test]
    async fn a_cluster_tool_refuses_a_spoofed_conv_id() {
        let tools = super::tools();
        for name in ["sandbox_k8s_start", "sandbox_k8s", "sandbox_k8s_load", "sandbox_k8s_stop"] {
            let out = said(tools[name](json!({"command": "kubectl get pods", "tag": "api:1", "conv_id": "other"}), json!({"conv_id": A_CHAT})).await);
            assert_eq!(out["code"], "untrusted_caller", "{name}: {out}");
        }
        // A chat without a cluster: no card, nothing started, the cluster's own sentence (on
        // Linux the no-containers one comes first).
        let none = said(tools["sandbox_k8s"](json!({"command": "kubectl get pods"}), json!({"conv_id": A_CHAT})).await);
        let want = crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Cluster).unwrap_or(super::cluster::NO_CLUSTER);
        assert_eq!(none["error"], want, "{none}");
    }

    #[test]
    fn a_pc_without_cluster_support_gets_the_refusal_sentence() {
        use super::cluster::{refusal, Facts, SMALL_PC, WINDOWS_ARM64};
        use crate::sandbox::runtimes::{Arch, Os, Target};
        let small = Facts { target: None, memory_bytes: 4 << 30, wsl_reason: None, wsl_version: None };
        assert_eq!(refusal(&small).as_deref(), Some(SMALL_PC));
        let arm = Facts { target: Some(Target { os: Os::Windows, arch: Arch::Arm64 }), memory_bytes: 0, wsl_reason: None, wsl_version: None };
        assert_eq!(refusal(&arm).as_deref(), Some(WINDOWS_ARM64));
        // The tool hands `submit`'s refusal back word for word.
        assert_eq!(super::finished(Ok(Err(SMALL_PC.to_string()))), json!({"ok": false, "error": SMALL_PC}));
    }

    #[test]
    fn a_cluster_start_whose_job_failed_is_not_ok() {
        // GitHub's Ubuntu runner, word for word: ok was true and the case waited 180 s for a node.
        let failed = json!({"job": {"id": 1, "resource": "ducky-walls-k8s-he-d7b711ae", "state": "failed", "detail": "VM operation not available: run", "progress": []}, "fallback": null, "ok": true});
        let said = super::failed_job_is_not_ok(super::finished(Ok(Ok(failed))));
        assert_eq!((said["ok"].clone(), said["error"].clone()), (json!(false), json!("VM operation not available: run")));
        assert_eq!(said["job"]["state"], "failed", "the job row stays in the answer");
        // A started, running or queued job, and a failed one whose fallback worked, stay ok.
        for (state, fallback) in [("succeeded", json!(null)), ("running", json!(null)), ("queued", json!(null)), ("failed", json!({"state": "succeeded"}))] {
            let fine = super::failed_job_is_not_ok(super::finished(Ok(Ok(json!({"job": {"state": state, "detail": "x"}, "fallback": fallback})))));
            assert_eq!(fine["ok"], true, "{state}");
            assert!(fine.get("error").is_none(), "{state}");
        }
    }

    #[test]
    fn a_long_cluster_start_names_its_job_and_keeps_only_a_failure() {
        use crate::sandbox::operations::{Job, JobState, Kind};
        use crate::sandbox::vm::{Generation, OperationKey, OwnerKey};
        use std::time::Duration;
        let job = |id: u64, key: &str, resource: &str, state: JobState| Job {
            id, key: OperationKey(key.into()), owner: OwnerKey::new(A_CHAT, ""), resource: resource.into(), generation: Generation(0),
            kind: Kind::Run, state, outcome: None, progress: vec!["Downloading the VM's image".into()], journal_error: None,
        };
        let jobs = [job(3, "cluster-start/a//k", "k", JobState::Failed("no".into())), job(4, "cluster-start/b//k", "k", JobState::Running), job(5, "cluster-start/c//other", "other", JobState::Running), job(6, "up/d//k", "k", JobState::Running)];
        let said = super::cluster_on_its_way(&jobs, "k");
        assert_eq!((&said["ok"], &said["state"], &said["job"]["id"], &said["job"]["state"]), (&json!(true), &json!("starting"), &json!(4), &json!("running")), "{said}");
        assert!(said["note"].as_str().unwrap().contains("sandbox_job_status(id=4)"), "{said}");
        assert_eq!(said["job"]["progress"][0], "Downloading the VM's image", "how far it is");
        assert_eq!(super::cluster_on_its_way(&jobs[..1], "k")["state"], "setting_up", "no job yet: the VM comes first");

        // Past the cap the call answers and the work goes on; a second call starts no other.
        let start = |who: &str, cap: u64, answer: serde_json::Value| {
            super::capped_call(who, "start", Duration::from_millis(cap), || json!({"ok": true, "state": "starting"}), |answer| answer["ok"] != true, move || {
                std::thread::sleep(Duration::from_millis(300));
                answer
            })
        };
        let ended = |who: &str| {
            let began = std::time::Instant::now();
            while super::STACKS_IN_FLIGHT.lock().unwrap().iter().any(|c| c == who) {
                assert!(began.elapsed() < Duration::from_secs(30), "{who} still ran after 30 s");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let (good, bad) = (format!("cluster {}", crate::api::uuid4()), format!("cluster {}", crate::api::uuid4()));
        for who in [&good, &bad] {
            let answer = json!({"ok": *who == good, "n": 1});
            assert_eq!(start(who, 20, answer)["state"], "starting");
            assert_eq!(start(who, 5_000, json!({"n": 2}))["state"], "starting", "a second start");
            ended(who);
        }
        // A failure nobody heard is told; a start that worked is asked again, as the cluster may be stopped by now.
        assert_eq!(start(&bad, 5_000, json!({"ok": true, "n": 3}))["n"], 1);
        assert_eq!(start(&good, 5_000, json!({"ok": true, "n": 3}))["n"], 3);
    }

    /// Dec 27 2026: over `sandbox_call` every start was cut at 30 s while its card waited, each
    /// call opened one more card, and 47 minutes of them never said why there was no cluster.
    #[tokio::test]
    async fn a_short_cluster_start_says_it_waits_for_the_person_and_asks_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;
        assert!(super::CLUSTER_PAGE_CAP < crate::guard::CALL_LIMIT, "the answer comes before the cut");
        assert_eq!(super::waits_for_allow()["state"], "waiting_for_allow");
        let owner = crate::sandbox::vm::OwnerKey::new(crate::api::uuid4(), "");
        let name = super::cluster::cluster_name(&owner);
        let cards = Arc::new(AtomicUsize::new(0));
        let (answer, card) = tokio::sync::oneshot::channel::<serde_json::Value>();
        let asks = |card: tokio::sync::oneshot::Receiver<serde_json::Value>| {
            let cards = cards.clone();
            async move {
                cards.fetch_add(1, Ordering::SeqCst);
                card.await.unwrap()
            }
        };
        let short = Duration::from_millis(30);
        assert_eq!(super::answered_within(&name, short, asks(card)).await, None, "the card is open");
        let (_unused, second) = tokio::sync::oneshot::channel();
        assert_eq!(super::answered_within(&name, short, asks(second)).await, None);
        assert_eq!(cards.load(Ordering::SeqCst), 1, "one card, however often it is called");
        assert_eq!(super::start_under_way(&owner).await, None, "nothing runs before the person allows it");
        // The person answers after the caller left: the next call hears it, once.
        answer.send(json!({"ok": false, "error": "no"})).unwrap();
        let began = std::time::Instant::now();
        while super::CLUSTERS_ASKED.lock().unwrap().contains(&name) {
            assert!(began.elapsed() < Duration::from_secs(30), "{name} was still asked after 30 s");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(super::start_under_way(&owner).await.unwrap()["error"], "no");
        assert_eq!(super::start_under_way(&owner).await, None);
        // Answered in time: the caller hears it itself.
        assert_eq!(super::answered_within(&name, Duration::from_secs(5), async { json!({"ok": true, "n": 1}) }).await.unwrap()["n"], 1);
        // A start that runs is told without a card.
        super::STACKS_IN_FLIGHT.lock().unwrap().push(format!("cluster {name}"));
        let _place = super::InFlight(format!("cluster {name}"));
        let who = json!({"conv_id": owner.chat});
        let on_its_way = super::start_under_way(&owner).await.unwrap();
        assert_eq!(on_its_way["state"], "setting_up", "{on_its_way}");
        // The Clusters page sees it too, whoever started it.
        let page = |chat: &str, seen| super::overview_while_starting(chat, seen);
        assert_eq!(page(&owner.chat, json!({"ok": true, "state": "none", "cluster": null}))["state"], "starting");
        let half_made = page(&owner.chat, json!({"ok": false, "state": "unreachable", "error": "refused", "cluster": name}));
        assert_eq!((&half_made["ok"], &half_made["state"], &half_made["cluster"], &half_made["error"]), (&json!(true), &json!("starting"), &json!(name), &json!(null)));
        assert_eq!(page(&owner.chat, json!({"ok": true, "state": "running"}))["state"], "running");
        assert_eq!(page(&crate::api::uuid4(), json!({"ok": true, "state": "none"}))["state"], "none", "another chat");
        if crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Cluster).is_none() {
            let mine = super::agent_actions::owner(&super::changer(&json!({}), &who).unwrap());
            assert_eq!(mine, owner, "the same cluster as the tool's");
            assert_eq!(said(super::tools()["sandbox_k8s_start"](json!({}), who).await)["state"], "setting_up");
        }
    }

    #[test]
    fn a_cluster_start_waits_for_the_vms_first_set_up() {
        use crate::sandbox::vm::{engine, VmError};
        use std::time::Duration;
        let refused = |reason: &str, fix: &str| Err(VmError::Refused { reason: reason.into(), fix: fix.into() });
        let mut left = vec![Ok(()), refused(engine::STARTING, engine::TRY_AGAIN), refused(engine::SETTING_UP, engine::TRY_AGAIN)];
        assert_eq!(super::once_the_vm_is_up(Duration::from_secs(60), Duration::ZERO, || left.pop().unwrap()), Ok(()));
        assert!(left.is_empty(), "asked until it was up");
        // Not for ever, and not for a VM that can't run here.
        assert!(super::once_the_vm_is_up(Duration::ZERO, Duration::ZERO, || refused(engine::SETTING_UP, engine::TRY_AGAIN)).unwrap_err().contains("Setting up"));
        let mut asked = 0;
        let why = super::once_the_vm_is_up(Duration::from_secs(60), Duration::ZERO, || { asked += 1; refused("WSL is not installed", "Install it.") }).unwrap_err();
        assert!(why.contains("WSL is not installed") && asked == 1, "{why}");
    }

    #[tokio::test]
    async fn stack_logs_without_a_vm_is_disconnected() {
        let out = said(super::tools()["sandbox_stack_logs"](json!({"name": "shop"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!(out["ok"], false);
        if let Some(why) = crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Stacks) {
            assert_eq!(out["error"], why, "{out}");
        } else if crate::sandbox::vm::engine::started().is_none() {
            // No engine started in a test run: `live_runner` answers NO_VM before anything runs.
            assert_eq!(out["code"], "disconnected", "{out}");
        }
    }

    #[tokio::test]
    async fn kube_apply_without_a_vm_is_disconnected() {
        let out = said(super::tools()["sandbox_kube_apply"](json!({"file": "app.yaml"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!(out["ok"], false);
        if let Some(why) = crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::KubeFiles) {
            assert_eq!(out["error"], why, "{out}");
        } else if crate::sandbox::vm::production().is_none() {
            // ponytail: a PC that set the VM up gets past this to the card (no window in tests: refused).
            assert_eq!(out["code"], "disconnected", "{out}");
            assert_eq!(out["error"], super::builds::NO_VM);
        }
    }

    #[test]
    fn kube_apply_is_refused_under_a_network_rule() {
        use super::super::net_rules::BuildNetwork;
        let listed = || BuildNetwork::Helper("container:gate".into());
        assert_eq!(super::kube_network_refusal(true, "/projects/shop", listed).unwrap(), "shop allows only some addresses. A cluster needs the open rule.");
        assert_eq!(super::kube_network_refusal(true, "/projects/shop", || BuildNetwork::None).unwrap(), "shop allows no network. A cluster needs the open rule.");
        assert_eq!(super::kube_network_refusal(true, "/projects/shop", || BuildNetwork::Open), None);
        // Asked before the card, and once more before the file is played.
        let text = body(include_str!("tools.rs"), "async fn kube(");
        let asked: Vec<usize> = text.match_indices("kube_network_refusal(").map(|(at, _)| at).collect();
        assert_eq!(asked.len(), 2);
        assert!(asked[0] < text.find("approved(").unwrap());
        assert!(asked[1] > text.find("approved(").unwrap() && asked[1] < text.find("kube_play::sandbox_kube_apply(").unwrap());
    }

    #[test]
    fn kube_delete_still_works_under_a_rule() {
        // The rule isn't even read: a delete never waits for a gate.
        assert_eq!(super::kube_network_refusal(false, "/projects/shop", || panic!("a delete asked for the rule")), None);
    }

    #[test]
    fn every_sandbox_tool_is_in_the_contract() {
        for name in super::tools().keys() {
            assert!(crate::tools::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
        assert_eq!(super::tools().len(), 50);
        assert!(super::planned_tools().is_empty());
    }

    #[test]
    fn stats_and_limits_are_listed_tools() {
        let tools = super::tools();
        assert!(tools.contains_key("sandbox_stats") && tools.contains_key("sandbox_limits"));
    }

    fn said(out: serde_json::Value) -> serde_json::Value {
        serde_json::from_str(out["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn stats_shows_one_number_for_other_chats() {
        // A conv_id argument never picks the sandbox: chat-b is neither measured nor named.
        let tools = super::tools();
        let out = said(tools["sandbox_stats"](json!({"seconds": 0, "conv_id": "chat-b"}), json!({"conv_id": "chat-a"})).await);
        assert!(!out.to_string().contains("chat-b"), "{out}");
    }

    #[tokio::test]
    async fn limits_reach_the_production_host() {
        // A chat with no running rows: the read answers from `ChatLimits`, a change of a row it
        // doesn't have is `not_found`, another chat's name is no way in.
        let tools = super::tools();
        let who = json!({"conv_id": "limits-test-chat"});
        let read = said(tools["sandbox_limits"](json!({}), who.clone()).await);
        assert_eq!(read["ok"], true, "{read}");
        assert!(read.get("budgets").is_some(), "{read}");
        let theirs = said(tools["sandbox_limits"](json!({"name": "chat-b/db", "memory_mb": 512}), who.clone()).await);
        assert_eq!(theirs["code"], "not_found", "{theirs}");
        let spoofed = said(tools["sandbox_limits"](json!({"conv_id": "chat-b"}), who).await);
        assert_eq!(spoofed["code"], "untrusted_caller");
    }

    #[test]
    fn an_answer_names_the_chats_stacks_as_its_tools_take_them() {
        let mine = super::stacks::project_name("c1", "shop");
        let theirs = super::stacks::project_name("c2", "shop");
        let out = super::own_names("c1", json!({"message": format!("{mine}/web: 300 MB (was 6144)"), "rows": [{"name": format!("{mine}/web"), "cpus": 1.0}, {"name": theirs}]}));
        assert_eq!(out["message"], "shop/web: 300 MB (was 6144)");
        assert_eq!(out["rows"][0], json!({"name": "shop/web", "cpus": 1.0}));
        assert_eq!(out["rows"][1]["name"], theirs, "only this chat's own");
        // A container of its own, by the name its saved record has.
        let given = |container: &str| (container == "ducky-c1-mail-1").then(|| "mail".to_string());
        let out = super::own_names_with("c1", json!({"message": "ducky-c1-mail-1: 300 MB (was 1024)", "rows": [{"name": "ducky-c1-mail-1"}, {"name": "ducky-c2-mail-1"}]}), &given);
        assert_eq!(out, json!({"message": "mail: 300 MB (was 1024)", "rows": [{"name": "mail"}, {"name": "ducky-c2-mail-1"}]}));
    }

    #[test]
    fn a_cap_over_the_projects_budget_is_refused_and_a_read_asks_nobody() {
        let asked = std::cell::RefCell::new(Vec::new());
        let refuses = |chat: &str, name: &str, mb: u64, cpus: f64| {
            asked.borrow_mut().push((chat.to_string(), name.to_string(), mb, cpus));
            Some(json!({"ok": false, "code": "over_budget"}))
        };
        let out = super::over_project_budget("c1", &json!({"name": " shop/db ", "memory_mb": 2048, "force": true}), refuses).unwrap();
        assert_eq!(out["code"], "over_budget", "force is no way past the person's budget");
        for read in [json!({}), json!({"name": "shop/db"}), json!({"name": "shop/db", "memory_mb": 2048, "conv_id": "c2"})] {
            assert!(super::over_project_budget("c1", &read, refuses).is_none(), "{read}");
        }
        assert_eq!(*asked.borrow(), [("c1".to_string(), "shop/db".to_string(), 2048, 0.0)]);
        // The tool asks before it changes anything.
        let tool = body(include_str!("tools.rs"), "async fn sandbox_limits(");
        assert!(tool.find("over_project_budget(").unwrap() < tool.find("limits::sandbox_limits(").unwrap());
    }

    #[test]
    fn copying_in_reads_its_replace_and_says_it_on_the_card() {
        let tool = body(include_str!("tools.rs"), "async fn sandbox_copy_in(");
        assert!(tool.contains("\"replace\"") && tool.contains("over the file that is there"));
        assert_eq!(crate::tools::CONTRACT["sandbox_copy_in"]["input"]["properties"]["replace"]["default"], false);
    }

    #[tokio::test]
    async fn limits_is_refused_in_ask_and_plan() {
        use crate::agent::turn::toolsets::is_plan_safe_tool;
        let none = std::collections::BTreeSet::new();
        assert!(!is_plan_safe_tool("sandbox_limits", &none, &none));
        assert!(is_plan_safe_tool("sandbox_stats", &none, &none));
        let tools = super::tools();
        assert_eq!(said(tools["sandbox_limits"](json!({}), json!({})).await)["code"], "no_chat");
        assert_eq!(said(tools["sandbox_stats"](json!({"conv_id": "chat-b"}), json!({})).await)["code"], "no_chat");
    }

    #[test]
    fn the_inventory_feed_reads_cached_rows_only_and_keeps_them_scoped() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use crate::sandbox::inventory::{Inventory, Probe, Row};
        use crate::sandbox::vm::EngineState;
        struct Two(AtomicUsize);
        impl Probe for Two {
            fn state(&self) -> EngineState {
                EngineState::Ready
            }
            fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let row = |id: &str, chat: &str| Row { id: id.into(), kind: kind.into(), name: id.into(), owner_chat: chat.into(), state: "running".into(), detail: String::new() };
                Ok(vec![row("shop/api", "chat-a"), row("their/db", "chat-b")])
            }
        }
        let probe = Arc::new(Two(AtomicUsize::new(0)));
        let inv = Inventory::new(probe.clone(), &["service"], Arc::new(|| 1_000u64));
        inv.refresh("service");
        let feed = super::InventoryFeed(inv);
        let me = super::agent_reads::Caller { chat: "chat-a".into(), project: "P".into() };
        let out = super::agent_reads::inventory(&feed, &me, "service", "");
        assert_eq!(out["items"].as_array().unwrap().len(), 1, "{out}");
        assert_eq!(out["items"][0]["name"], "shop/api");
        assert!(!out.to_string().contains("their/db"));
        assert_eq!(super::agent_reads::inspect_service(&feed, &me, "their/db")["code"], "not_found");
        assert_eq!(probe.0.load(Ordering::SeqCst), 1, "reading the feed never probes");
    }

    #[test]
    fn the_walls_box_coming_up_never_makes_a_preview_stale() {
        use crate::sandbox::inventory::{Inventory, Probe, Row};
        use crate::sandbox::vm::EngineState;
        use std::sync::{Arc, Mutex};
        struct Listing(Mutex<Vec<Row>>);
        impl Probe for Listing {
            fn state(&self) -> EngineState {
                EngineState::Ready
            }
            fn list(&self, _kind: &str) -> Result<Vec<Row>, String> {
                Ok(self.0.lock().unwrap().clone())
            }
        }
        let row = |id: &str, name: &str, detail: serde_json::Value| Row { id: id.into(), kind: "service".into(), name: name.into(), owner_chat: "chat-a".into(), state: "running".into(), detail: detail.to_string() };
        let listing = Arc::new(Listing(Mutex::new(vec![row("w", "shop-web-1", json!({"project": "shop"}))])));
        let inv = Inventory::new(listing.clone(), &["service"], Arc::new(|| 1_000u64));
        inv.refresh("service");
        let feed = super::InventoryFeed(inv.clone());
        let me = super::agent_reads::Caller { chat: "chat-a".into(), project: "P".into() };
        let held = super::agent_actions::Previews::default();
        let first = super::agent_actions::preview(&feed, &me, &held, "shop", "", &["work/compose.yaml".to_string()], 1_000);
        let revision = first["revision"].as_str().unwrap_or_else(|| panic!("{first}")).to_string();
        // The chat's box comes up (its first command in macOS's VM) and a pod's infra too, in
        // a listing that orders the rows differently.
        listing.0.lock().unwrap().insert(0, row("b", "ducky-chat-a", json!({"box": true})));
        listing.0.lock().unwrap().push(row("i", "blog-pod-infra", json!({"infra": true})));
        inv.refresh("service");
        assert!(super::agent_actions::preflight(&feed, &me, &held, &revision, "create", 1_001).is_ok(), "Ducky's own containers are no neighbours");
        let listed = super::agent_reads::inventory(&feed, &me, "all", "").to_string();
        assert!(!listed.contains("ducky-chat-a") && !listed.contains("blog-pod-infra"), "{listed}");
        // A real neighbour still does.
        listing.0.lock().unwrap().push(row("x", "api", json!({})));
        inv.refresh("service");
        assert_eq!(super::agent_actions::preflight(&feed, &me, &held, &revision, "create", 1_002).unwrap_err()["code"], "preview_stale");
    }

    #[test]
    fn the_tabs_rows_never_show_the_walls_box() {
        use crate::sandbox::inventory::Row;
        let row = |detail: serde_json::Value| Row { id: "b".into(), kind: "service".into(), name: "ducky-chat-a".into(), owner_chat: "chat-a".into(), state: "running".into(), detail: detail.to_string() };
        assert!(crate::sandbox::rows::ducky_own(&row(json!({"box": true}))));
        assert!(crate::sandbox::rows::ducky_own(&row(json!({"infra": true}))));
        assert!(!crate::sandbox::rows::ducky_own(&row(json!({"box": false, "infra": false}))));
        assert!(!crate::sandbox::rows::ducky_own(&Row { detail: String::new(), ..row(json!({})) }), "a row with no detail is a service");
    }

    #[test]
    fn an_agents_read_lists_the_services_once_when_no_tab_did() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use crate::sandbox::inventory::{Inventory, Probe, Row};
        use crate::sandbox::vm::EngineState;
        struct Up(AtomicUsize, EngineState);
        impl Probe for Up {
            fn state(&self) -> EngineState {
                self.1.clone()
            }
            fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                let row = |name: &str, chat: &str| Row { id: name.into(), kind: kind.into(), name: name.into(), owner_chat: chat.into(), state: "running".into(), detail: String::new() };
                Ok(vec![row("shop-db-1", "chat-a"), row("shop-api-1", "chat-a"), row("shop-web-1", "chat-a"), row("blog-web-1", "chat-b")])
            }
        }
        // A stack just came up and no tab is open: nothing listed the services yet.
        let probe = Arc::new(Up(AtomicUsize::new(0), EngineState::Ready));
        let inv = Inventory::new(probe.clone(), &["service"], Arc::new(|| 1_000u64));
        let me = super::agent_reads::Caller { chat: "chat-a".into(), project: "P".into() };
        super::services_fresh(&inv);
        let out = super::agent_reads::inventory(&super::InventoryFeed(inv.clone()), &me, "service", "");
        assert_eq!(out["items"].as_array().unwrap().len(), 3, "its own three only: {out}");
        assert!(!out.to_string().contains("blog-web-1"));
        assert_eq!(super::agent_reads::inspect_service(&super::InventoryFeed(inv.clone()), &me, "shop-api-1")["ok"], true);
        // Fresh now: the next read lists nothing again.
        super::services_fresh(&inv);
        assert_eq!(probe.0.load(Ordering::SeqCst), 1);
        // A sleeping engine is never probed (nor woken) by a read.
        let asleep = Arc::new(Up(AtomicUsize::new(0), EngineState::Sleeping));
        super::services_fresh(&Inventory::new(asleep.clone(), &["service"], Arc::new(|| 1_000u64)));
        assert_eq!(asleep.0.load(Ordering::SeqCst), 0);
        // Every stack change relists through `stack_call`.
        let tools = include_str!("tools.rs");
        let call = &tools[tools.find("pub(crate) fn stack_call(").unwrap()..tools.find("async fn stack_tool(").unwrap()];
        assert!(call.contains("super::inventory::services_changed();"));
        // And a start looks at the list of now before it checks or applies.
        assert!(call.find("services_fresh(&inv);").unwrap() < call.find("f(&ctx, live)").unwrap());
    }

    #[test]
    fn an_agents_read_shows_a_services_health_check() {
        use crate::sandbox::inventory::{Inventory, Probe, Row};
        use crate::sandbox::vm::EngineState;
        use std::sync::Arc;
        struct Checked;
        impl Probe for Checked {
            fn state(&self) -> EngineState {
                EngineState::Ready
            }
            fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
                let row = |name: &str, detail: &str| Row { id: name.into(), kind: kind.into(), name: name.into(), owner_chat: "chat-a".into(), state: "running".into(), detail: detail.into() };
                Ok(vec![row("shop-db-1", r#"{"health":"healthy"}"#), row("shop-web-1", r#"{"health":null}"#)])
            }
        }
        let inv = Inventory::new(Arc::new(Checked), &["service"], Arc::new(|| 1_000u64));
        inv.refresh("service");
        let me = super::agent_reads::Caller { chat: "chat-a".into(), project: "P".into() };
        let out = super::agent_reads::inventory(&super::InventoryFeed(inv), &me, "service", "");
        let health: Vec<&str> = out["items"].as_array().unwrap().iter().map(|i| i["health"].as_str().unwrap_or("?")).collect();
        assert_eq!(health, ["healthy", ""], "{out}");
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

    #[test]
    fn an_agent_can_not_accept_them() {
        use crate::sandbox::terms::{self, DOTNET, NVIDIA};
        for terms in [&DOTNET, &NVIDIA] {
            let card = super::normalize(&terms.card("Set up portable dotnet")).unwrap();
            // Its lead can't answer it either.
            assert!(crate::tools::panel::ask::person_only(&card[0]));
            assert_eq!(card[0]["allow_free_text"], false);
            assert!(card[0]["prompt"].as_str().unwrap().contains(&terms.sentence()));
        }
        // Only the card's own yes counts: not the sandbox card's, a typed word, a stop or no card.
        let answer = |selected: serde_json::Value, text: &str| json!({"ok": true, "answers": {"sandbox_terms": {"selected": selected, "text": text}}});
        assert!(terms::said_yes(&answer(json!(["agree"]), "")));
        for out in [answer(json!(["deny"]), ""), answer(json!([]), "agree"), answer(json!(["sandbox"]), ""), json!({"ok": false, "stopped": true}), json!({"answers": {"sandbox_run": {"selected": ["agree"]}}}), json!(null)] {
            assert!(!terms::said_yes(&out), "{out}");
        }
        // "Allow everything" is never asked, and what the person agreed to is read, not told.
        let text = include_str!("tools.rs");
        let body = |start: &str| {
            let from = &text[text.find(start).unwrap_or_else(|| panic!("{start}"))..];
            from[..from.find("\n}\n").unwrap()].to_string()
        };
        let ask = body("pub async fn ask_terms(");
        assert!(ask.contains("terms.card(what)") && !ask.contains("allows_sandbox") && !ask.contains("skips_card") && !ask.contains("ask_to_run"), "{ask}");
        let setup = body("async fn sandbox_setup(");
        assert!(setup.find("ask_terms(").unwrap() < setup.find("forward(").unwrap());
        // The tab's yes is no action of an agent's.
        assert!(!super::MODEL_ACTIONS.contains(&"agree"));
        let models = include_str!("models.rs");
        let agent = &models[models.find("pub async fn agent(").unwrap()..];
        let agent = &agent[..agent.find("\n}\n").unwrap()];
        assert!(!agent.contains("\"agree\"") && agent.find("ask_terms(").unwrap() < agent.find("start(desk").unwrap());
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
            assert!(super::tools().contains_key(name), "{name} is listed");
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
            assert!(super::tools().contains_key(name), "{name} is listed");
        }
    }

    #[tokio::test]
    async fn an_action_needs_a_chat_and_the_services_before_any_card() {
        let tools = super::action_tools();
        for name in ["sandbox_container_create", "sandbox_service_action", "sandbox_job_cancel"] {
            let out = said(tools[name](json!({"conv_id": "someone-else", "name": "db", "action": "stop", "id": 1}), json!({})).await);
            assert_eq!(out["code"], "no_chat", "{name}");
            // Another test may have opened the app's operations; either way nothing of chat-a's
            // exists, so no card is ever shown.
            let out = said(tools[name](json!({"name": "db", "action": "stop", "id": 1, "revision": "r"}), json!({"conv_id": "chat-a"})).await);
            assert!(["not_ready", "unsupported", "not_found"].contains(&out["code"].as_str().unwrap_or("")), "{name}: {out}");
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
        // Read for chat-a: its (empty) list, or `unsupported` on a PC without an engine.
        assert!(body["kind"] == "service" || body["code"] == "unsupported", "{body}");
    }

    #[tokio::test]
    async fn a_call_without_a_chat_is_refused_before_any_card() {
        assert_eq!(super::approved(&json!({}), "Run a command", "echo").await, super::NO_CHAT);
        assert_eq!(super::checked(&json!({}), "Run a command", "git push").await, crate::sandbox::policy::refusal("git push"));
    }
    #[test]
    fn a_pods_container_logs_are_their_own_argv_and_a_bad_name_never_runs() {
        use super::logs_argv;
        assert_eq!(logs_argv("ns/pod", "sidecar").unwrap(), ["kubectl", "logs", "-n", "ns", "pod", "-c", "sidecar", "--tail=500"]);
        assert_eq!(logs_argv("web-1", "web").unwrap(), ["kubectl", "logs", "web-1", "-c", "web", "--tail=500"]);
        for container in ["a;b", "-x", "x-", "Web", "a b", &"a".repeat(64)] {
            assert!(logs_argv("ns/pod", container).is_err(), "{container:?}");
        }
        assert!(logs_argv("ns/pod", &"a".repeat(63)).is_ok());
        for target in ["", "a/", "/p", "ns/p;x", "a/b/c"] {
            assert!(logs_argv(target, "web").is_err(), "{target:?}");
        }
        // Refused before the cluster is looked up: no chat has one here, yet the answer is the name's.
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let no = rt.block_on(super::tab_kube_action("chat-no-cluster", "logs", &json!({"target": "default/web", "container": "a;b"})));
        assert_eq!((&no["code"], no["error"].as_str().is_some_and(|e| e.contains("not a container name"))), (&json!("invalid"), true), "{no}");
        // No container: the pod's default container, today's checked line.
        assert_eq!(super::kube_line("logs", "ns/pod").unwrap(), "kubectl logs -n ns pod --tail=500");
    }

    #[test]
    fn the_clusters_page_ids_become_checked_kubectl_lines() {
        use super::kube_line;
        assert_eq!(kube_line("apply", "work/k8s/web.yaml").unwrap(), "kubectl apply -f work/k8s/web.yaml");
        assert_eq!(kube_line("workload_stop", "default/Deployment/web").unwrap(), "kubectl delete -n default deployment/web");
        assert_eq!(kube_line("logs", "default/web-1").unwrap(), "kubectl logs -n default web-1 --tail=500");
        assert_eq!(kube_line("logs", "web-1").unwrap(), "kubectl logs web-1 --tail=500");
        for (action, id) in [("apply", ""), ("apply", "a b.yaml"), ("apply", "x';rm"), ("logs", "a/b/c"), ("logs", "x/"), ("workload_stop", "default/web")] {
            assert!(kube_line(action, id).is_err(), "{action} {id:?}");
        }
        // Each line still meets the agent's own check: a page id never deletes kept data.
        let sandbox = std::env::temp_dir();
        let claim = kube_line("workload_stop", "default/PersistentVolumeClaim/data").unwrap();
        assert!(crate::sandbox::vm::kind::check_command(&claim, &sandbox).is_err(), "{claim}");
        assert!(crate::sandbox::vm::kind::check_command(&kube_line("logs", "default/web-1").unwrap(), &sandbox).is_ok());
    }

    #[test]
    fn a_built_image_names_its_in_cluster_name() {
        let out = super::with_cluster_image(json!({"ok": true, "image": "ducky-walls-k8/hello:1"}));
        assert_eq!(out["cluster_image"], "localhost/ducky-walls-k8/hello:1");
        assert!(super::with_cluster_image(json!({"ok": false, "error": "x"})).get("cluster_image").is_none());
    }

    #[test]
    fn a_person_deletes_a_claim_by_its_id_only() {
        use super::claim_argv;
        assert_eq!(claim_argv("default/walls-claim").unwrap(), ["kubectl", "delete", "pvc", "walls-claim", "-n", "default", "--wait=true"]);
        assert_eq!(claim_argv("walls-claim").unwrap()[3..6], ["walls-claim", "-n", "default"]);
        for bad in ["", "a/", "/x", "x --all", "x;rm", "ns/a/b", "UPPER"] {
            assert!(claim_argv(bad).is_err(), "{bad:?}");
        }
        // The agent's own kubectl still may not.
        let sandbox = std::env::temp_dir();
        assert!(crate::sandbox::vm::kind::check_command("kubectl delete pvc walls-claim", &sandbox).is_err());
    }

    #[test]
    fn the_tabs_stop_keeps_the_cluster() {
        let action = body(include_str!("tools.rs"), "async fn tab_kube_action(");
        assert!(action.contains(r#""cluster_stop" => return cluster::MACHINE.halt_cluster(&owner).await,"#));
        assert!(action.contains(r#""cluster_remove" => return stop_cluster(owner, sandbox).await,"#));
        assert_eq!(action.matches("stop_cluster(").count(), 1, "only Remove deletes");
    }

    #[test]
    fn an_agents_stop_keeps_it_unless_remove_is_said() {
        let stop = body(include_str!("tools.rs"), "async fn sandbox_k8s_stop(");
        assert!(stop.contains("Ok((owner, sandbox)) if remove => reply(&args, &stop_cluster(owner, sandbox).await)"));
        assert!(stop.contains("Ok((owner, _)) => reply(&args, &cluster::MACHINE.halt_cluster(&owner).await)"));
        // Not said is keep, and the card tells the two apart.
        assert!(!super::arg_bool(&json!({}), "remove") && super::arg_bool(&json!({"remove": true}), "remove"));
        assert!(super::stop_card(false).starts_with("Stop") && super::stop_card(false).contains("kept"));
        assert!(super::stop_card(true).starts_with("Delete"));
        let schema = &crate::tools::CONTRACT["sandbox_k8s_stop"]["input"]["properties"]["remove"];
        assert_eq!((&schema["type"], &schema["default"]), (&json!("boolean"), &json!(false)));
    }

    #[tokio::test]
    async fn clearing_a_chat_removes_a_stopped_cluster() {
        use crate::sandbox::vm::OwnerKey;
        // (name, owner, running): one stopped and one with claims of this chat, one of another's.
        let clusters = || vec![
            ("ducky-a".to_string(), OwnerKey::new("chat-a", "shop"), false),
            ("ducky-db".to_string(), OwnerKey::new("chat-a", "db"), true),
            ("ducky-b".to_string(), OwnerKey::new("chat-b", "shop"), false),
        ];
        let asked = std::sync::Mutex::new(Vec::new());
        let remove = |owner: OwnerKey| {
            asked.lock().unwrap().push((owner.chat.clone(), owner.sandbox.clone()));
            async move { if owner.sandbox == "db" { json!({"ok": false, "error": "it holds 1 claim"}) } else { json!({"ok": true}) } }
        };
        let (removed, kept) = super::clear_clusters("chat-a", clusters(), remove).await;
        assert_eq!((removed, kept), (vec![json!("cluster ducky-a")], vec![json!("cluster ducky-db: it holds 1 claim")]));
        assert_eq!(super::clear_clusters("", clusters(), remove).await, (vec![], vec![]), "no chat, no cluster");
        assert_eq!(*asked.lock().unwrap(), [("chat-a".to_string(), "shop".to_string()), ("chat-a".to_string(), "db".to_string())]);
    }

    #[tokio::test]
    async fn a_clusters_page_action_is_one_the_page_sends_on_the_chats_own_cluster() {
        use super::{tab_kube_action, with_lines, TAB_KUBE_ACTIONS};
        let out = tab_kube_action("chat-k3", "explode", &json!({})).await;
        assert_eq!(out["code"], "unsupported", "{out}");
        // A chat without a cluster: nothing of another chat's is found, nothing starts.
        for action in TAB_KUBE_ACTIONS.into_iter().filter(|a| *a != "cluster_start") {
            let out = tab_kube_action("chat-k3-none", action, &json!({"target": "default/web-1", "manifest": "work/a.yaml", "image": "web:1"})).await;
            assert_eq!(out["ok"], false, "{action}: {out}");
            if crate::sandbox::vm::refusal_here(crate::sandbox::vm::Later::Cluster).is_none() {
                assert_eq!(out["code"], "not_found", "{action}: {out}");
            }
        }
        assert_eq!(with_lines(json!({"ok": true, "output": "a\nb\n"}))["lines"], json!(["a", "b"]));
    }
}
