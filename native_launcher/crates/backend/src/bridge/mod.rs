//! The UEFN listener bridge: its HTTP client ([`listener`]) and the editor lease every
//! write takes ([`gateway`]), a Verse build's save-first step ([`save_first`]), the island
//! watch's host ([`island_host`]), the guard against the other PC's locks ([`island_locks`])
//! and the change record of editor commands ([`editor_ops`], [`editor_record`]). Its panel
//! methods are Restart listener ([`revive`]), the listener status ([`status`]) and Deploy
//! ([`deploy`]); Epic's and the person's nested MCP servers are
//! `crate::mcp::nested`.

pub mod bridge_version;
pub mod deploy;
pub mod dynamic_tools;
pub mod editor_ops;
pub mod editor_record;
pub mod gateway;
pub mod import_check;
pub mod island_host;
pub mod island_locks;
pub mod listener;
pub mod revive;
pub mod save_first;
pub mod status;
pub mod stuck_watch;

use std::collections::HashMap;
use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method};

pub fn methods() -> HashMap<&'static str, Method> {
    revive::methods().into_iter().chain(status::methods()).chain(deploy::methods()).collect()
}

/// Test routes: one listener command on a stand-in listener's port, its health, and the lease.
pub fn routes(api: Arc<Api>) -> Router {
    // The test backend stands for the app process.
    island_host::install(Arc::clone(&api));
    let send = |Json(body): Json<Value>| async move {
        let client = listener::listener();
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            if port != client.port() {
                client.set_port(port);
            }
        }
        let timeout = body["timeout"].as_f64().unwrap_or(listener::REQUEST_TIMEOUT_S);
        let params = body.get("params").cloned().unwrap_or(json!({}));
        // `identity`: the caller a tool would pass, whose run journals the change.
        let identity = Some(body["identity"].clone()).filter(Value::is_object).unwrap_or_else(|| json!({"conv_id": body["chat"]}));
        let sent = client.send_as(&identity, body["command"].as_str().unwrap_or_default(), &params, timeout).await;
        Json(match sent {
            Ok(result) => json!({"ok": true, "result": result}),
            Err(e) => json!({"ok": false, "kind": e.kind(), "error": e.message()}),
        })
    };
    let health = |Json(body): Json<Value>| async move {
        let client = listener::listener();
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            client.set_port(port);
        }
        Json(json!({"health": client.health(body["timeout"].as_f64().unwrap_or(1.0)).await}))
    };
    let lease = |Json(body): Json<Value>| async move {
        let taken = gateway::try_lease(body["chat"].as_str().unwrap_or_default(), body["op"].as_str().unwrap_or_default()).await;
        Json(json!({"taken": taken, "holder": gateway::lease_holder().await}))
    };
    // A build or push's save-first step, with `work` standing in for the workflow request; or
    // (`reload`) what a clean build does for a level opened past its Verse errors.
    let save_first = |Json(body): Json<Value>| async move {
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            listener::listener().set_port(port);
        }
        if body["reload"] == true {
            return Json(json!({"reloaded": save_first::reload_level_after_clean_build("").await}));
        }
        let (ran, unsaved) = save_first::around(body["command"].as_str().unwrap_or_default(), async { true }).await;
        Json(unsaved.map_or_else(|| json!({"ran": ran}), |why| json!({"ran": ran, "unsaved": why})))
    };
    // The island watch's host and the lock guard: `uefn_running` stands for the process check.
    let island = move |Json(body): Json<Value>| async move {
        let client = listener::listener();
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            client.set_port(port);
        }
        island_host::set_uefn_running_for_tests(body["uefn_running"].as_bool());
        Json(match body["op"].as_str().unwrap_or_default() {
            "open_island" => json!({"island": island_host::open_island().await}),
            "wake" => {
                island_host::wake();
                Value::Null
            }
            // The lock list a watch round would have written.
            "set_locks" => {
                let Some(api) = island_host::app() else { return Json(Value::Null) };
                let Ok(store) = api.repos.store().await else { return Json(Value::Null) };
                let written = crate::store::kv::set_doc(store, "workspace_state", "island_locks".into(), body["doc"].clone()).await;
                json!({"ok": written.is_ok()})
            }
            "lock_refusal" => {
                let params = body.get("params").cloned().unwrap_or(json!({}));
                json!({"refusal": client.lock_refusal(client.port(), body["command"].as_str().unwrap_or_default(), &params).await})
            }
            _ => Value::Null,
        })
    };
    // A revive against a stand-in listener and a stand-in Epic MCP (`epic_url`).
    let revived = |Json(body): Json<Value>| async move {
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            listener::listener().set_port(port);
        }
        let wait = std::time::Duration::from_secs_f64(body["boot_wait"].as_f64().unwrap_or(0.0));
        let out = revive::revive(body["epic_url"].as_str().unwrap_or_default(), body["reload_if_online"] != false, wait).await;
        Json(json!({"result": out, "source": revive::error_source("listener_restart", &out)}))
    };
    // One status fetch against a stand-in listener (`epic_url`: a stand-in Epic MCP port;
    // `epic_owner`: the program taken to listen there).
    let status = |Json(body): Json<Value>| async move {
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            listener::listener().set_port(port);
        }
        island_host::set_uefn_running_for_tests(body["uefn_running"].as_bool());
        if body["forget"] == true {
            status::forget_project();
        }
        let s = |k: &str| body[k].as_str().unwrap_or_default().to_string();
        let found = crate::mcp::epic::probe_stand_in(&s("selected_root"), &s("epic_url"), &s("epic_owner")).await;
        Json(status::fetch_with(&s("selected_root"), found).await)
    };
    // The old-bridge check on a test's own registry folder (`root`); nothing is ever stopped
    // or exits here: `stop_old_bridges` gets no processes and records what it would stop.
    let version = |Json(body): Json<Value>| async move {
        let s = |k: &str| body[k].as_str().unwrap_or_default().to_string();
        let root = std::path::PathBuf::from(s("root"));
        Json(match s("op").as_str() {
            "is_older" => json!(bridge_version::is_older(&s("version"), &s("than"))),
            "version_tuple" => json!(bridge_version::version_tuple(&s("version"))),
            "outdated_reason" => json!(bridge_version::outdated_reason(&s("version"), &s("than"))),
            "note_app" => json!(bridge_version::note_running_app(&s("version"), &root).is_ok()),
            "running_app" => json!(bridge_version::running_app(&root)),
            "registered" => json!(bridge_version::registered_bridges(&root)),
            "ensure_current" => {
                bridge_version::reset_for_tests();
                let out = bridge_version::ensure_current(&s("role"), &s("version"), Some(&root), Some(|| ()));
                json!({"refused": out.err()})
            }
            "stop_old" => {
                let killed = std::sync::Mutex::new(Vec::new());
                let kill = |pid: i64| {
                    killed.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
                    true
                };
                let stopped = bridge_version::stop_old_bridges(&s("version"), &root, Some(Vec::new()), Some(&kill), Some(""));
                json!({"stopped": stopped, "killed": *killed.lock().unwrap_or_else(|e| e.into_inner())})
            }
            _ => Value::Null,
        })
    };
    // A stuck-call row and its first check, as `stuck_watch` records them.
    let stuck = |Json(body): Json<Value>| async move {
        let inner = body["tool"].as_str().unwrap_or_default();
        let (message, payload, counts) = stuck_watch::stuck_row(inner, body["seconds"].as_f64().unwrap_or_default(), &body["identity"]);
        let first = stuck_watch::first_check(inner, body["limit"].as_f64(), &body["arguments"]);
        Json(json!({"message": message, "payload": payload, "counts": counts, "first_check": first}))
    };
    // The listener commands' passthrough tools, against a stand-in listener's port.
    let dynamic = |Json(body): Json<Value>| async move {
        if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
            listener::listener().set_port(port);
        }
        Json(match body["op"].as_str().unwrap_or_default() {
            "never" => json!(dynamic_tools::NEVER_EXPOSE),
            "manifest" => json!(dynamic_tools::manifest().await),
            "listings" => {
                let existing = body["existing"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect();
                json!(dynamic_tools::listings(body["manifest"].as_array().map(Vec::as_slice).unwrap_or_default(), &existing))
            }
            "call" => json!(dynamic_tools::call(&json!({}), body["command"].as_str().unwrap_or_default(), &body["args"], &body["params"]).await),
            _ => Value::Null,
        })
    };
    // `ship_newest`'s listener step against a stand-in listener's port.
    let ship_api = Arc::clone(&api);
    let ship = move |Json(body): Json<Value>| {
        let api = Arc::clone(&ship_api);
        async move {
            if let Some(port) = body["port"].as_u64().and_then(|p| u16::try_from(p).ok()) {
                listener::listener().set_port(port);
            }
            Json(match deploy::ship_listener(&api).await {
                Ok(changed) => json!({"changed": changed}),
                Err(e) => json!({"error": e}),
            })
        }
    };
    Router::new()
        .route("/__rs/bridge/ship_listener", post(ship))
        .route("/__rs/bridge/dynamic", post(dynamic))
        .route("/__rs/bridge/version", post(version))
        .route("/__rs/bridge/stuck", post(stuck))
        .route("/__rs/bridge/status", post(status))
        .route("/__rs/bridge/revive", post(revived))
        .route("/__rs/bridge/island", post(island))
        .route("/__rs/bridge/save_first", post(save_first))
        .route("/__rs/bridge/send", post(send))
        .route("/__rs/bridge/health", post(health))
        .route("/__rs/bridge/lease", post(lease))
}
