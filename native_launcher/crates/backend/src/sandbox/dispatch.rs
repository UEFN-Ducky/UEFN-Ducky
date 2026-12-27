//! The sandbox's call table: which handler answers each `sandbox_*` call by name.
//!
//! [`super::call`] checks the name and the chat, then hands over to [`route`]. A feature
//! joins by adding one [`Route`] to [`TABLE`] (and its name to `CALLS`); `run: None` keeps
//! a name known but unavailable, so it answers `unavailable` and nothing runs (no host
//! shell, no fallback).
//!
//! Families: lifecycle (`open`, `status`, `clear`), command (`run`, `output`), program
//! (`launch`, `look`, `stop`, `relaunch`, `ports`) and service (`http`, `fetch`, `clone`,
//! `worktree`, `setup`, `mcp`). The panel's methods (`sandbox_apps`, …) stay in
//! [`super::methods`]; `shutdown` and pruning stay in `mod.rs`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{fail, gitops, mcp, number, programs, strings, text, waiting, Fields, DEFAULT_MEMORY_MB};
use crate::api::Api;

/// What a handler gives back: `Ok` with the answer, `Err` with the reason (see [`answer`]).
pub type Answer<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;
/// One call's handler: the backend, the checked chat id and the call's arguments.
pub type Handler = for<'a> fn(&'a Arc<Api>, &'a str, &'a Fields) -> Answer<'a>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    Lifecycle,
    Command,
    Program,
    Service,
}

#[derive(Clone, Copy)]
pub struct Route {
    pub name: &'static str,
    pub family: Family,
    /// `None`: known, but unavailable here (answers [`unavailable`]).
    pub run: Option<Handler>,
}

macro_rules! routes {
    ($($name:literal => $family:ident, $handler:ident;)*) => {
        [$(Route { name: $name, family: Family::$family, run: Some($handler as Handler) },)*]
    };
}

/// Every call by name; `CALLS` in `mod.rs` lists the same names.
pub static TABLE: [Route; 17] = routes! {
    "open" => Lifecycle, open;
    "status" => Lifecycle, status;
    "clear" => Lifecycle, clear;
    "run" => Command, run;
    "output" => Command, output;
    "launch" => Program, launch;
    "look" => Program, look;
    "stop" => Program, stop;
    "relaunch" => Program, relaunch;
    "ports" => Program, ports;
    "http" => Service, http;
    "fetch" => Service, fetch;
    "clone" => Service, clone;
    "worktree" => Service, worktree;
    "setup" => Service, setup;
    "mcp" => Service, mcp_call;
    "allow_local" => Lifecycle, allow_local;
};

pub fn find(name: &str) -> Option<&'static Route> {
    TABLE.iter().find(|route| route.name == name)
}

/// A listed agent tool by its short name (`inventory` for `sandbox_inventory`), for a caller
/// that sends every `sandbox_*` tool here: the bridge's tool server (`sandbox_tools.py`
/// `_forward`). The Rust tool itself answers, with the call's chat as its caller, so its own
/// scope checks, Allow cards and "not in this version" sentences hold. `None`: no such tool.
/// Without it the 14 tools beyond [`TABLE`] answered `unknown sandbox call` there (S9.23).
pub async fn agent_tool(name: &str, args: &Fields) -> Option<Value> {
    let run = *super::tools::tools().get(format!("sandbox_{name}").as_str())?;
    let mut args = args.clone();
    // The chat is the caller's, never an argument (`changer` refuses a `conv_id` argument).
    let conv = args.remove("conv_id").unwrap_or(Value::Null);
    Some(plain(run(Value::Object(args), json!({"conv_id": conv})).await))
}

/// An agent tool's MCP text answer as the object `sandbox_call` callers read.
fn plain(out: Value) -> Value {
    let said = out["content"][0]["text"].as_str().unwrap_or_default();
    match serde_json::from_str::<Value>(said) {
        Ok(value) if value.is_object() => value,
        _ if out["isError"] == true => fail(said.to_string()),
        _ => json!({"ok": true, "result": said}),
    }
}

/// One call for a chat whose id is already checked.
pub async fn route(api: &Arc<Api>, name: &str, conv_id: &str, args: &Fields) -> Value {
    match find(name) {
        Some(route) => run_route(route, api, conv_id, args).await,
        None => fail(format!("unknown sandbox call '{name}'")),
    }
}

pub async fn run_route(route: &Route, api: &Arc<Api>, conv_id: &str, args: &Fields) -> Value {
    match route.run {
        Some(handler) => answer(handler(api, conv_id, args).await),
        None => unavailable(route.name),
    }
}

/// The one error mapping: an object answer as is, anything else under `result`, `Err` as a failure.
pub fn answer(result: Result<Value, String>) -> Value {
    match result {
        Ok(out) if out.is_object() => out,
        Ok(out) => json!({"ok": true, "result": out}),
        Err(error) => fail(error),
    }
}

pub fn unavailable(name: &str) -> Value {
    json!({"ok": false, "unavailable": true, "error": format!("The sandbox call '{name}' is not available on this PC; nothing ran.")})
}

// ── handlers ────────────────────────────────────────────────────────────────

fn int(args: &Fields, key: &str) -> i64 {
    number(args, key, 0.0) as i64
}

fn pid(args: &Fields) -> u32 {
    u32::try_from(int(args, "pid")).unwrap_or(0)
}

fn truthy(args: &Fields, key: &str) -> bool {
    crate::store::pyjson::truthy(args.get(key).unwrap_or(&Value::Null))
}

fn or(value: String, default: &str) -> String {
    if value.is_empty() { default.to_string() } else { value }
}

fn object(args: &Fields, key: &str) -> Fields {
    args.get(key).and_then(Value::as_object).cloned().unwrap_or_default()
}

fn open<'a>(_api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { super::open_for(conv_id, &text(args, "project")).await })
}

fn status<'a>(_api: &'a Arc<Api>, conv_id: &'a str, _args: &'a Fields) -> Answer<'a> {
    Box::pin(super::status(conv_id))
}

fn clear<'a>(api: &'a Arc<Api>, conv_id: &'a str, _args: &'a Fields) -> Answer<'a> {
    Box::pin(super::clear(api, conv_id))
}

fn run<'a>(api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    // With `image` (S7.1) the command runs in that image, never in a host shell.
    if !text(args, "image").trim().is_empty() {
        return Box::pin(super::image_run(api, conv_id, args));
    }
    if !(truthy(args, "may_wait") && truthy(args, "background")) {
        return Box::pin(run_now(api, conv_id, args));
    }
    Box::pin(async move {
        let command = text(args, "command");
        let key = format!("{conv_id}/{command}");
        let (api, conv, args) = (Arc::clone(api), conv_id.to_string(), args.clone());
        let (app, cid, row_key) = (Arc::clone(&api), conv.clone(), key.clone());
        let start = move || -> super::Started {
            Box::pin(async move {
                let out = run_now(&app, &cid, &args).await?;
                if let Some(session) = out["session_id"].as_str() {
                    waiting::runs_as(format!("{cid}/terminal-{session}"), &row_key);
                }
                Ok(out)
            })
        };
        super::when_room(&api, &conv, key, command, Box::new(start)).await
    })
}

async fn run_now(api: &Arc<Api>, conv_id: &str, args: &Fields) -> Result<Value, String> {
    super::run_command(api, conv_id, &text(args, "command"), &or(text(args, "shell"), "bash"), number(args, "timeout_s", 600.0), truthy(args, "background"), truthy(args, "trace")).await
}

fn output<'a>(_api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { Ok(super::output_when(conv_id, &text(args, "session_id"), int(args, "offset"), &text(args, "wait_for"), number(args, "timeout_s", crate::terminals::wait::DEFAULT_S)).await) })
}

/// The socket cap is the watchdog's (S8.53): `programs::start` wakes it and every running
/// sandbox program is one of its rows, so a program dialling in a loop is stopped before
/// Windows runs out of ports (Dec 13 2026). An agent's (`may_wait`) waits while the memory
/// budget is nearly used up; a person's click never does.
fn launch<'a>(api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    if !truthy(args, "may_wait") {
        return Box::pin(launch_now(conv_id, args));
    }
    Box::pin(async move {
        let name = or(text(args, "name"), std::path::Path::new(&text(args, "program")).file_name().and_then(|n| n.to_str()).unwrap_or("program"));
        let key = format!("{conv_id}/{name}");
        let above = waiting::above_budget(number(args, "memory_mb", DEFAULT_MEMORY_MB) as i64);
        let (cid, args, row_key) = (conv_id.to_string(), args.clone(), key.clone());
        let start = move || -> super::Started {
            Box::pin(async move {
                let out = launch_now(&cid, &args).await?;
                // Without a name of its own it runs under the program's full file name.
                if let Some(name) = out["name"].as_str() {
                    waiting::runs_as(format!("{cid}/{name}"), &row_key);
                }
                Ok(out)
            })
        };
        let mut out = super::when_room(api, conv_id, key, name, Box::new(start)).await?;
        if let Some(note) = above {
            super::add_hint(&mut out, &note);
        }
        Ok(out)
    })
}

async fn launch_now(conv_id: &str, args: &Fields) -> Result<Value, String> {
    let memory_mb = number(args, "memory_mb", DEFAULT_MEMORY_MB) as i64;
    super::launch(conv_id, &text(args, "program"), strings(args.get("args")), &text(args, "cwd"), &text(args, "name"), strings(args.get("ports")), object(args, "env"), object(args, "files"), memory_mb).await
}

fn look<'a>(api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move {
        let tail = if args.contains_key("tail_chars") { int(args, "tail_chars") } else { 4000 };
        Ok(super::look(api, conv_id, pid(args), truthy(args, "capture_window"), int(args, "hwnd"), tail).await)
    })
}

fn stop<'a>(api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move {
        let session_id = text(args, "session_id");
        if !session_id.is_empty() {
            return Ok(super::stop_background(api, conv_id, &session_id).await);
        }
        let p = pid(args);
        let mut out = programs::stop(conv_id, p).await;
        if p == 0 {
            let stopped_sessions = super::stop_all_background_images(conv_id).await;
            if !stopped_sessions.is_empty() {
                out["stopped_sessions"] = json!(stopped_sessions);
            }
        }
        Ok(out)
    })
}

fn relaunch<'a>(_api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { super::relaunch(conv_id, &text(args, "name")).await })
}

// The plugin host's owned_ports (Browser tools) asks here: Rust launches the programs, so
// Python's own list is empty and every sandbox page was refused (Dec 13 2026).
/// An agent asking for local servers (S3.13): always the person's answer, never a switch and
/// never an Allow card; any `on` argument is ignored. The switch is the panel's `walls_allow_local`.
fn allow_local<'a>(_api: &'a Arc<Api>, conv_id: &'a str, _args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { Ok(super::local_servers::request(conv_id)) })
}

fn ports<'a>(_api: &'a Arc<Api>, conv_id: &'a str, _args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { Ok(json!({"ok": true, "ports": super::served_ports(conv_id).await})) })
}

fn http<'a>(_api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { Ok(super::http(conv_id, int(args, "port"), &text(args, "method"), &or(text(args, "path"), "/"), args.get("body"), &object(args, "headers"), number(args, "timeout_s", 30.0)).await) })
}

fn fetch<'a>(_api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { super::fetch_into(conv_id, &text(args, "url"), &text(args, "name"), &text(args, "sha256"), number(args, "max_mb", 800.0)).await })
}

fn clone<'a>(_api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { gitops::clone(conv_id, &text(args, "repo"), &text(args, "ref"), &text(args, "name")).await.map_err(|error| format!("GitError: {error}")) })
}

fn worktree<'a>(api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move {
        gitops::worktree(api, conv_id, &text(args, "repo_path"), &or(text(args, "commit"), "HEAD"), &text(args, "name"), &strings(args.get("copy")), &text(args, "copy_from")).await.map_err(|error| format!("GitError: {error}"))
    })
}

fn setup<'a>(_api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move { super::setup(conv_id, &text(args, "runtime")).await })
}

fn mcp_call<'a>(api: &'a Arc<Api>, conv_id: &'a str, args: &'a Fields) -> Answer<'a> {
    Box::pin(async move {
        let calls = args.get("calls").and_then(Value::as_array).cloned().unwrap_or_default();
        let owned = if text(args, "url").is_empty() { Vec::new() } else { super::served_ports(conv_id).await };
        Ok(mcp::call(api, conv_id, &text(args, "command"), strings(args.get("args")), &text(args, "url"), calls, truthy(args, "list_tools"), object(args, "env"), &text(args, "cwd"), number(args, "timeout_s", 300.0), &owned).await)
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;

    fn api() -> Arc<Api> {
        let base = std::env::temp_dir().join(format!("ducky-box-dispatch-{}", crate::api::uuid4()));
        Api::new(Arc::new(crate::store::http::Repos::new(base)), HashMap::new())
    }

    #[test]
    fn every_legacy_call_has_one_route_in_its_family() {
        let names: HashSet<&str> = TABLE.iter().map(|route| route.name).collect();
        assert_eq!(names.len(), TABLE.len(), "a name is routed twice");
        assert_eq!(names, super::super::CALLS.into_iter().collect::<HashSet<_>>());
        assert!(TABLE.iter().all(|route| route.run.is_some()), "a legacy call lost its handler");
        let family = |name| find(name).map(|route| route.family);
        assert_eq!(family("open"), Some(Family::Lifecycle));
        assert_eq!(family("run"), Some(Family::Command));
        assert_eq!(family("launch"), Some(Family::Program));
        assert_eq!(family("http"), Some(Family::Service));
    }

    #[test]
    fn every_panel_method_is_still_registered() {
        let methods = super::super::methods();
        for name in ["sandbox_apps", "sandbox_call", "sandbox_delete", "sandbox_open_folder", "sandbox_relaunch", "sandbox_status", "sandbox_stop_program", "walls_allow_local"] {
            assert!(methods.contains_key(name), "{name} is gone from methods()");
        }
    }

    #[test]
    fn the_allow_is_a_panel_method_and_not_a_tool() {
        assert!(super::super::methods().contains_key("walls_allow_local"), "the person's switch is a panel method");
        assert!(find("walls_allow_local").is_none(), "no call path reaches the switch");
        assert!(find("allow_local").is_some_and(|route| route.run.is_some()), "an agent's ask has its own answer");
    }

    #[tokio::test]
    async fn an_agent_asking_gets_the_person_answer() {
        let api = api();
        let conv = format!("chat-dispatch-allow-{}", crate::api::uuid4());
        let args = Fields::from_iter([("on".to_string(), json!(true)), ("local_servers".to_string(), json!(true))]);
        let out = route(&api, "allow_local", &conv, &args).await;
        assert_eq!(out, super::super::local_servers::request(&conv));
        assert_eq!(out["needs"], "person");
        assert!(!super::super::local_servers::allowed(&conv), "an agent's call never switches it on");
    }

    #[test]
    fn answers_map_one_way() {
        assert_eq!(answer(Ok(json!({"ok": true, "x": 1}))), json!({"ok": true, "x": 1}));
        assert_eq!(answer(Ok(json!([1]))), json!({"ok": true, "result": [1]}));
        assert_eq!(answer(Err("no".into())), json!({"ok": false, "error": "no"}));
    }

    #[tokio::test]
    async fn an_unregistered_call_is_refused_by_name() {
        let api = api();
        let out = route(&api, "nope", "chat-dispatch", &Fields::new()).await;
        assert_eq!(out, json!({"ok": false, "error": "unknown sandbox call 'nope'"}));
        // `call` refuses it before the chat check or pruning.
        let out = super::super::call(&api, "nope", &Fields::new()).await;
        assert_eq!(out["error"], "unknown sandbox call 'nope'");
    }

    /// S9.23: every `sandbox_*` tool agents are listed reaches a handler by its short name,
    /// a legacy route or the agent tool itself; none answers `unknown sandbox call`.
    #[test]
    fn every_listed_sandbox_tool_resolves_by_its_short_name() {
        let agent = super::super::tools::tools();
        let listed: Vec<&String> = crate::tools::CONTRACT.keys().filter(|n| n.starts_with("sandbox_")).collect();
        assert!(listed.len() > TABLE.len(), "the contract lists the sandbox tools: {listed:?}");
        for name in listed {
            let short = &name["sandbox_".len()..];
            assert!(find(short).is_some() || agent.contains_key(name.as_str()), "{name} has no route by '{short}'");
        }
        for short in ["os", "inventory", "limits", "stats", "events", "stack_up", "stack_down", "stack_logs", "inspect_service", "service_action", "project_preview", "job_status", "job_cancel", "k8s", "kube_delete"] {
            assert!(agent.contains_key(format!("sandbox_{short}").as_str()), "sandbox_{short}");
        }
    }

    #[tokio::test]
    async fn a_listed_tool_by_short_name_answers_through_call() {
        let api = api();
        let conv = format!("chat-dispatch-agent-{}", crate::api::uuid4());
        let with_chat = Fields::from_iter([("conv_id".to_string(), json!(conv))]);
        // A read: answered with no card (there is no window in tests, so a card would refuse).
        let out = super::super::call(&api, "os", &with_chat).await;
        assert_eq!(out["ok"], true, "{out}");
        // A stack tool reaches its handler, not `unknown sandbox call` (no window in tests: its
        // card refuses; on Linux the no-containers sentence comes first).
        let mut stack = with_chat.clone();
        stack.insert("name".into(), json!("web"));
        let out = super::super::call(&api, "stack_down", &stack).await;
        let error = out["error"].as_str().unwrap_or_default();
        assert!(!error.contains("unknown sandbox call") && !error.contains("not in this version"), "{out}");
        if let Some(why) = super::super::vm::refusal_here(super::super::vm::Later::Stacks) {
            assert_eq!(out["error"], why, "{out}");
        }
    }

    #[test]
    fn an_agent_answer_reads_as_an_object() {
        let said = |text: &str, error: bool| json!({"content": [{"type": "text", "text": text}], "isError": error});
        assert_eq!(plain(said(r#"{"ok":true,"os":"pc"}"#, false)), json!({"ok": true, "os": "pc"}));
        assert_eq!(plain(said("Error executing tool x: no", true)), json!({"ok": false, "error": "Error executing tool x: no"}));
        assert_eq!(plain(said("plain words", false)), json!({"ok": true, "result": "plain words"}));
    }

    #[test]
    fn only_an_agents_launch_and_background_run_may_wait() {
        let source = include_str!("dispatch.rs");
        let body = |head: &str| {
            let rest = &source[source.find(head).unwrap()..];
            rest[..rest.find("\n}\n").unwrap()].to_string()
        };
        assert!(body("fn run<'a>(").contains(r#"if !(truthy(args, "may_wait") && truthy(args, "background"))"#));
        assert!(body("fn launch<'a>(").contains(r#"if !truthy(args, "may_wait")"#));
        // The mark comes from the agent's tools alone; the tab's relaunch goes straight to `launch`.
        let tools = include_str!("tools.rs");
        assert_eq!(tools.split("#[cfg(test)]\nmod tests").next().unwrap().matches("\"may_wait\"").count(), 2);
        assert!(!body("fn relaunch<'a>(").contains("when_room"));
    }

    #[tokio::test]
    async fn a_missing_adapter_is_unavailable_and_starts_nothing() {
        let api = api();
        let image = Route { name: "image", family: Family::Service, run: None };
        let out = run_route(&image, &api, "chat-dispatch-image", &Fields::new()).await;
        assert_eq!(out["ok"], false);
        assert_eq!(out["unavailable"], true);
        assert!(programs::of("chat-dispatch-image").is_empty(), "nothing started for an unavailable call");
    }

    // A real program in a throwaway chat's sandbox (under app data), stopped and removed after.
    #[tokio::test]
    async fn a_launch_leaves_a_watched_row() {
        // A real program in a sandbox folder: walls connected and off (never connected = refused).
        programs::connect_walls_off();
        let api = api();
        let conv = format!("chat-dispatch-watch-{}", crate::api::uuid4());
        let (program, args) = if cfg!(windows) { ("powershell", json!(["-NoProfile", "-Command", "Start-Sleep 20"])) } else { ("sleep", json!(["20"])) };
        let call = Fields::from_iter([("program".to_string(), json!(program)), ("args".to_string(), args)]);
        let out = route(&api, "launch", &conv, &call).await;
        let pid = out["pid"].as_i64();
        let watched = super::super::watchdog::watched_pids(&crate::proc::table());
        programs::stop(&conv, 0).await;
        if let Ok(dir) = super::super::paths::sandbox_dir(&conv, false) {
            let _ = std::fs::remove_dir_all(dir);
        }
        let pid = pid.unwrap_or_else(|| panic!("the launch started: {out}"));
        assert!(watched.contains(&pid), "the watchdog watches the launched program {pid}");
    }
}
