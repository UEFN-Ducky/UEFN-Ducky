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
/// Every tool is offered today: only the box OS is left out, and `sandbox_os` stays.
pub fn offered(name: &str) -> bool {
    feature_of(name).and_then(super::vm::not_in_this_version).is_none()
}

/// `sandbox_os` as agents read it while a Linux OS is not in this version.
pub const SANDBOX_OS_NOW: &str = "Read the operating system this chat's sandbox runs as, or switch it back to this PC. \
Choosing a Linux OS is not in this version of Ducky: run a command in an image instead (sandbox_run with image). \
No argument: the current OS. os='pc': back to this PC's own OS, for a sandbox an earlier version set to Linux. \
Refuses any other os, and setting it in Ask and Plan mode.";

/// A tool's description for this version when it differs from the contract's; `None`: the contract's.
pub fn description_now(name: &str) -> Option<&'static str> {
    (name == "sandbox_os" && super::vm::not_in_this_version(super::vm::Later::BoxOs).is_some()).then_some(SANDBOX_OS_NOW)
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
    let out = forward(&who, "open", json!({})).await;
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
    let why = approved(&who, &format!("Set up portable {runtime}"), "Downloaded once into Ducky's tools folder; nothing changes on the PC.").await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    reply(&args, &forward(&who, "setup", json!({"runtime": runtime})).await)
}

/// What `sandbox_run` hands the dispatcher: every argument of its schema. `image` decides
/// where the command runs (`dispatch::run`): one left out here would run it on the PC instead.
fn run_fields(args: &Value) -> Value {
    let expect = given(args, "expect_minutes", json!(0)).as_f64().unwrap_or(0.0).max(0.0);
    json!({
        "command": arg_str(args, "command"), "shell": given(args, "shell", json!("bash")), "timeout_s": given(args, "timeout_s", json!(600.0)),
        "expect_minutes": expect, "background": arg_bool(args, "background"),
        "image": arg_str(args, "image"), "trace": arg_bool(args, "trace"),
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
        let lines = tokio::task::spawn_blocking(move || super::vm::production().map(|engine| agent_feed::last_lines(engine.as_ref(), &row.owner_chat, &row.name)).unwrap_or_default());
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
    fresh(&["service"]).await;
    let row = my_container(&who, &asked);
    if let Some(out) = part_action(&args, &who, row.as_ref(), &action).await {
        return reply(&args, &out);
    }
    let name = row.map_or(asked, |row| row.name);
    let now = agent_reads::now_ms();
    acted(&args, &who, |ops, feed, me| agent_actions::plan_service_action(ops, feed, me, agent_actions::previews(), &name, &action, &revision, now)).await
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
    use super::{agent_reads, no_chat, reply, scoped_feed};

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
            stats_answer(stats::meter(), &stats::Live, feed.as_ref(), &me, &targets, &asked, &pods, &mut wait)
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

/// `sandbox_limits(name, memory_mb, cpus, force)`: reads and changes caps, so an action (never
/// in Ask or Plan). The chat's own production host ([`super::resource_control::limits_host`]),
/// the budgets and caps level now; a `conv_id` argument is `untrusted_caller`. Blocks.
async fn sandbox_limits(args: Value, who: Value) -> Value {
    use super::resource_control as rc;
    let Some(me) = agent_reads::caller(&who) else { return reply(&args, &no_chat()) };
    let asked = args.clone();
    let out = tokio::task::spawn_blocking(move || {
        let out = super::vm::limits::sandbox_limits(&rc::limits_host(&me.chat), rc::budgets(), rc::caps_level(), &asked);
        // A read leaves no line; a change (or one refused) does.
        if ["memory_mb", "cpus"].iter().any(|cap| asked.get(*cap).is_some_and(|v| !v.is_null())) {
            noted(&me.chat, &arg_str(&asked, "name"), super::events::Kind::Limit, "limits", &out);
            crate::api::usage_events::sandbox_limits_set("row", "agent", &out);
        }
        out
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

/// `sandbox_image_build(context, tag, dockerfile, timeout_s, no_cache)`: builds inside Ducky's
/// VM, recorded in the chat's build history (`builds::image_build`). The context is checked
/// (`builds::parse`) before the card; links out of the sandbox are refused inside the build.
async fn sandbox_image_build(args: Value, who: Value) -> Value {
    let me = match changer(&args, &who) {
        Ok(me) => me,
        Err(no) => return reply(&args, &no),
    };
    let sandbox = match super::paths::sandbox_dir(&me.chat, false) {
        Ok(dir) => dir,
        Err(why) => return refused(&args, why),
    };
    let req = match builds::parse(&args, &sandbox, &me.chat) {
        Ok(req) => req,
        Err(why) => return refused(&args, why),
    };
    if super::vm::production().is_none() {
        return reply(&args, &disconnected());
    }
    let why = approved(&who, &builds::allow_card(&arg_str(&args, "context")), &format!("tag {}", req.tag)).await;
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
    let engine = super::vm::production();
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
    if super::vm::production().is_none() {
        return reply(&args, &disconnected());
    }
    let file = arg_str(&args, "file");
    let what = if apply { format!("Run the Kubernetes file {file}") } else { format!("Stop what the Kubernetes file {file} started") };
    let why = approved(&who, &what, &file).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    let (chat, played) = (me.chat.clone(), file.clone());
    let out = tokio::task::spawn_blocking(move || {
        let engine = super::vm::production().ok_or_else(|| builds::NO_VM.to_string())?;
        let (owner, runtime) = (agent_actions::owner(&me), kube_play::runtime_dir());
        let done = if apply {
            kube_play::sandbox_kube_apply(&*engine, &owner, &sandbox, &runtime, &file, &kube_play::port_answers)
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
    /// Each image as a run names it, resolved; `pull` pulls the ones not there. The missing ones.
    fn each(&self, images: &[String], pull: bool) -> Result<Vec<String>, String> {
        use super::vm::run_image::{image_ok, unresolved_message, Resolver};
        if let Some(engine) = super::vm::production() {
            engine.wake().map_err(|error| error.to_string())?;
        }
        let (resolver, hist) = (super::registry::shared(), builds::history(&self.chat));
        let mut missing = Vec::new();
        for image in images {
            image_ok(image)?;
            let full = super::containers::run_name(&self.owner, image, &hist)?;
            let resolved = resolver.resolve(&self.owner, &full).map_err(|why| unresolved_message(image, &why))?;
            if !resolved.cached {
                if pull {
                    resolver.pull(&self.owner, &full, &resolved, builds::BASE_PULL_TIMEOUT).map_err(|why| unresolved_message(image, &why))?;
                }
                missing.push(image.clone());
            }
        }
        Ok(missing)
    }
}

/// `owner`'s [`StackImages`]: the Compose page's service jobs pull through them too.
pub(crate) fn stack_images(owner: &super::vm::OwnerKey) -> impl stacks::Images {
    StackImages { owner: owner.clone(), chat: owner.chat.clone() }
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
    // The VM stays up for the whole call: while `down` stops a stack its containers are no
    // longer "running", so nothing else held it and the idle stop cut the call (S6.11).
    let _held = super::vm::engine::started().map(|engine| engine.hold());
    let Some(feed) = scoped_feed() else { return agent_reads::unsupported() };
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
            caps: super::vm::caps_level(),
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
    if let Some(what) = change {
        let why = approved(&who, &what, &arg_str(&args, "name")).await;
        if !why.is_empty() {
            return refused(&args, why);
        }
    }
    let asked = args.clone();
    let out = tokio::task::spawn_blocking(move || {
        // Only `sandbox_stack_up` wakes the VM and downloads: the one that can outlast a call.
        if !download {
            return stack_call(&me, &sandbox, false, |ctx| f(ctx, &asked));
        }
        let chat = me.chat.clone();
        let key = stacks::asked_key(&sandbox, &arg_str(&asked, "file"), &arg_str(&asked, "name"), &arg_str(&asked, "revision"));
        capped_stack_call(&chat, &key, STACK_UP_CAP, move || stack_call(&me, &sandbox, true, |ctx| f(ctx, &asked)))
    })
    .await;
    reply(&args, &out.unwrap_or_else(|_| agent_reads::failed("The stack tool stopped unexpectedly.", "internal")))
}

/// How long `sandbox_stack_up` holds its call: under the agents' 120 s tool wait. A VM wake
/// on macOS (`stacks::wake_vm`) never came back in CI, so every call hung past 120 s and each
/// retry stacked another waiting thread.
const STACK_UP_CAP: std::time::Duration = std::time::Duration::from_secs(90);

/// What a stack call past its cap (or one asked while the chat's last is still going) answers.
pub const STACK_STILL_RUNNING: &str = "The stack call is still running (Ducky's VM is waking or docker-compose is downloading); it goes on by itself. Call sandbox_stack_up again in a minute.";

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
    use std::sync::{Arc, Mutex};
    let still = || agent_reads::failed(STACK_STILL_RUNNING, "busy");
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
                if !key.is_empty() {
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
        let io = super::panel::podman_io().ok_or("the container engine is not running")?;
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

/// `sandbox_k8s_start()`: a `cluster-start` job through `project_services::submit` (the tab's
/// path); a PC that can't run clusters answers `cluster::refusal`'s sentence unchanged.
async fn sandbox_k8s_start(args: Value, who: Value) -> Value {
    let (_, owner) = match cluster_owner(&args, &who) {
        Ok(it) => it,
        Err(no) => return reply(&args, &no),
    };
    if let Some(no) = later(&args, super::vm::Later::Cluster) {
        return no;
    }
    let why = approved(&who, "Start this sandbox's Kubernetes cluster", &cluster::cluster_name(&owner)).await;
    if !why.is_empty() {
        return refused(&args, why);
    }
    reply(&args, &start_cluster_job(owner).await)
}

/// `owner`'s `cluster-start` job through `project_services::submit`.
async fn start_cluster_job(owner: super::vm::OwnerKey) -> Value {
    use super::project_services::{self as ps, Change, Input, Verb};
    let out = tokio::task::spawn_blocking(move || {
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
    })
    .await;
    failed_job_is_not_ok(finished(out))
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
        Ok((owner, _)) => reply(&args, &cluster::MACHINE.load_image(&owner, &tag).await),
        Err(no) => reply(&args, &no),
    }
}

/// `sandbox_k8s_stop()`: deletes this chat's disposable cluster, never while it keeps data
/// (named volumes counted through `containers::with_live`; unknown keeps the cluster).
async fn sandbox_k8s_stop(args: Value, who: Value) -> Value {
    match on_my_cluster(&args, &who, "Delete this sandbox's test cluster").await {
        Ok((owner, sandbox)) => reply(&args, &stop_cluster(owner, sandbox).await),
        Err(no) => reply(&args, &no),
    }
}

/// Deletes `owner`'s cluster unless it keeps data (`cluster::stop_cluster`).
async fn stop_cluster(owner: super::vm::OwnerKey, sandbox: std::path::PathBuf) -> Value {
    let (chat, project) = (owner.chat.clone(), owner.sandbox.clone());
    let retained = tokio::task::spawn_blocking(move || super::containers::with_live(&chat, &project, &sandbox, |live| live.volumes.list(&chat).len()))
        .await
        .unwrap_or_else(|_| Err("the volume list stopped unexpectedly".into()));
    cluster::MACHINE.stop_cluster(&owner, retained).await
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
        return start_cluster_job(owner).await;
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
        // ponytail: Stop and Remove both delete the disposable cluster, as sandbox_k8s_stop does; a
        // stop that keeps the node needs its own cluster.rs call.
        "cluster_stop" | "cluster_remove" => return stop_cluster(owner, sandbox).await,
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
        let mut out = json!({"ok": true, "os": now, "choices": os_choices()});
        if let Some(why) = super::vm::not_in_this_version(super::vm::Later::BoxOs) {
            // A choice an earlier build saved is said with its way back.
            out["note"] = json!(if now.is_empty() { why } else { super::vm::SAVED_BOX_OS });
        }
        return reply(&args, &out);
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
        use crate::sandbox::vm::{self, NO_BOX_OS};
        // Each of the nine is gated by its feature, and the gate lets it through to its handler
        // on every OS: Linux runs its containers in Ducky's Lima VM like the Mac.
        for name in CONTAINER_TOOLS {
            let what = super::feature_of(name).unwrap_or_else(|| panic!("{name} has no feature"));
            let gate = super::later(&json!({}), what);
            assert!(gate.is_none(), "{name}: refused before its handler: {gate:?}");
            assert_eq!(vm::not_in_this_version(what), None, "{name} is in this version");
        }
        // The OS choice: a Linux box is refused whatever its name, before the card; none is offered.
        let chat = json!({"conv_id": A_CHAT});
        for os in ["ubuntu", "debian", "windows95"] {
            let answer = said(super::sandbox_os(json!({"os": os}), chat.clone()).await);
            assert_eq!((&answer["ok"], &answer["error"]), (&json!(false), &json!(NO_BOX_OS)), "{os}");
        }
        assert!(super::os_choices().is_empty());
        assert_eq!(super::os_choice("pc").unwrap().0, "", "back to this PC stays");
        // In each gated entry point the gate comes right after the caller check (a spoofed
        // conv_id stays `untrusted_caller`) and before a folder, the card and any job.
        let tools = include_str!("tools.rs");
        for (head, caller) in [("async fn kube(", "changer("), ("async fn stack_tool(", "changer("), ("async fn sandbox_k8s_start(", "cluster_owner("), ("fn own_cluster(", "cluster_owner(")] {
            let text = body(tools, head);
            let gate = text.find("later(").or_else(|| text.find("refusal_here(")).or_else(|| text.find("not_in_this_version(")).unwrap_or_else(|| panic!("{head} is not gated"));
            assert!(text.find(caller).unwrap() < gate, "{head}: the caller is checked first");
            for after in ["sandbox_dir(", "approved(", "spawn_blocking(", "has_cluster(", "production()"] {
                assert!(gate < text.find(after).unwrap_or(usize::MAX), "{head}: the gate comes before {after}");
            }
        }
        // What is still left out: the box OS alone, naming what to use instead.
        let left: Vec<&str> = vm::ALL_LATER.into_iter().filter_map(vm::not_in_this_version).collect();
        assert_eq!(left, [NO_BOX_OS]);
        assert!(NO_BOX_OS.ends_with("Run a command in an image instead: sandbox_run with image."));
    }

    #[test]
    fn agents_are_offered_the_stack_kube_and_cluster_tools_again() {
        use crate::sandbox::vm::{self, Later};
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
            assert!(super::description_now(name).is_none(), "{name}");
            assert!(!row["description"].as_str().unwrap_or_default().contains("not in this version"), "{name}");
        }
        // sandbox_os stays for the way back, and no longer says a Linux OS can be chosen.
        let os = rows.iter().find(|row| row["name"] == "sandbox_os").expect("sandbox_os");
        let text = os["description"].as_str().unwrap();
        assert_eq!(text, super::SANDBOX_OS_NOW);
        assert!(text.contains("os='pc'") && text.contains("not in this version of Ducky") && !text.contains("ubuntu"), "{text}");
        assert_eq!(os["inputSchema"], crate::tools::CONTRACT["sandbox_os"]["input"]);
        assert!(vm::not_in_this_version(Later::BoxOs).is_some() && super::description_now("sandbox_run").is_none());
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
        assert_eq!((&plain["image"], &plain["trace"], &plain["shell"], &plain["background"]), (&json!(""), &json!(false), &json!("bash"), &json!(false)));
        // The tool sends exactly these; nothing is built beside them.
        let tools = include_str!("tools.rs");
        assert!(body(tools, "async fn sandbox_run(").contains("forward(&who, \"run\", run_fields(&args))"));
        // Every field the dispatcher's `run` reads is one the tool sends: none can drift away.
        let dispatch = include_str!("dispatch.rs");
        let run = body(dispatch, "fn run<'a>(");
        let read: Vec<&str> = run.split("args, \"").skip(1).filter_map(|rest| rest.split('"').next()).collect();
        assert!(read.contains(&"image") && read.contains(&"trace") && read.contains(&"command"), "{read:?}");
        for name in read {
            assert!(fields.get(name).is_some(), "the dispatcher reads `{name}`, sandbox_run does not send it");
        }
        // With an image the command goes to the image run and never falls through to a host shell.
        let image = run.find("return Box::pin(super::image_run(api, conv_id, args))").expect("the image run");
        assert!(image < run.find("super::run_command(").expect("the host run"));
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
        // A Linux box is not in this version: none is offered, and the note says so.
        assert_eq!((&out["choices"], &out["note"]), (&json!([]), &json!(crate::sandbox::vm::NO_BOX_OS)), "{out}");
    }

    #[tokio::test]
    async fn sandbox_os_refuses_a_spoofed_conv_id() {
        let out = said(super::tools()["sandbox_os"](json!({"os": "ubuntu", "conv_id": "other"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!(out["code"], "untrusted_caller", "{out}");
    }

    #[tokio::test]
    async fn sandbox_os_refuses_an_unknown_os_with_the_choices() {
        // While a Linux box is not in this version, any OS but this PC's answers that sentence
        // and names no choice; the id check behind it stays for when the choice is back.
        let out = said(super::tools()["sandbox_os"](json!({"os": "windows95"}), json!({"conv_id": A_CHAT})).await);
        assert_eq!((&out["ok"], &out["error"]), (&json!(false), &json!(crate::sandbox::vm::NO_BOX_OS)), "{out}");
        assert_eq!(super::os_choice("windows95").unwrap_err()["code"], "bad_request");
        assert_eq!(super::os_choice("pc").unwrap().0, "");
        assert_eq!(super::os_choice("").unwrap().0, "", "\"\" is this PC, not Debian");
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
    fn every_sandbox_tool_is_in_the_contract() {
        for name in super::tools().keys() {
            assert!(crate::tools::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
        assert_eq!(super::tools().len(), 36);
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
