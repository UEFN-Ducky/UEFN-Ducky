//! The MCP server agents connect to ([`server`]), the gates around a Rust tool's call
//! ([`gates`]), its calls' time limits ([`limits`]), its link to the Python tool server
//! ([`passthrough`]) and the nested MCP servers it calls ([`nested`]). Its panel methods
//! are the IDE setup ([`ide`]: the `uefn` entry in each IDE's MCP config).
//!
//! A tool in `crate::tools::table()` runs here; any other passes through to Python.

pub mod bridge_proxy;
pub mod catalog;
pub mod dispatch;
pub mod epic_array_set;
pub mod gates;
pub mod ide;
pub mod limits;
pub mod login_path;
pub mod nested;
pub mod passthrough;
pub mod plugin_gate;
pub mod registry;
pub mod server;

use std::collections::HashMap;
use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::api::{Api, Method};

pub fn methods() -> HashMap<&'static str, Method> {
    ide::methods().into_iter().collect()
}

/// Test routes: `/mcp` itself, `/__rs/mcp/limit` (a call's limit and the words an agent
/// hears past it, for any name and arguments), `/__rs/mcp/gate` (the refusal a Rust tool's
/// call gets before it runs) and `/__rs/mcp/publish` (stdio agents relay to this `/mcp`).
pub fn routes(api: Arc<Api>) -> Router {
    let limit = |Json(body): Json<Value>| async move {
        let name = body["name"].as_str().unwrap_or_default();
        let args = body.get("arguments").cloned().unwrap_or(json!({}));
        let inner = limits::inner_name(name, &args);
        let limit = limits::call_limit(name, inner, false);
        Json(json!({"inner": inner, "limit": limit, "message": limit.map(|l| limits::timed_out_message(inner, l))}))
    };
    // One nested MCP call, on the server a test names (`deadline`: its own limit).
    let nested = |Json(body): Json<Value>| async move {
        let s = |k: &str| body[k].as_str().unwrap_or_default().to_string();
        let args = body.get("arguments").cloned().unwrap_or(json!({}));
        let out = nested::pool().call_tool(&s("server"), &s("url"), &s("tool"), &args, body["uefn"] == true, body["deadline"].as_f64()).await;
        Json(match out {
            Ok(text) => json!({"ok": true, "text": text}),
            Err(error) => json!({"ok": false, "error": error}),
        })
    };
    let gated = Arc::clone(&api);
    let gate = move |Json(body): Json<Value>| async move {
        let name = body["name"].as_str().unwrap_or_default();
        // `mode`: that mode's block alone, without a chat to read it from.
        let why = match body["mode"].as_str() {
            Some(mode) => Some(gates::mode_block_reason(mode, name)).filter(|why| !why.is_empty()),
            None => gates::before(&gated, name, &body["identity"]).await,
        };
        Json(json!({"refusal": why}))
    };
    // `ducky_get_tools` / `ducky_call_tool` as an agent calls them (`servers`: the nested
    // servers to keep first).
    let dispatched = |Json(body): Json<Value>| async move { Json(dispatch::probe(&body).await) };
    let publish = |Json(body): Json<Value>| async move {
        let done = server::publish(body["origin"].as_str().unwrap_or_default()).await;
        Json(json!({"ok": done.is_ok()}))
    };
    // The IDE check's handshake with a stand-in bridge a test names (it starts a program:
    // test backends only).
    let probe = |Json(body): Json<Value>| async move {
        if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
            return Json(Value::Null);
        }
        let args: Vec<String> = body["args"].as_array().into_iter().flatten().filter_map(|a| a.as_str().map(String::from)).collect();
        let (ok, detail) = ide::probe_stdio(body["command"].as_str().unwrap_or_default(), &args, std::time::Duration::from_secs(15)).await;
        Json(json!({"ok": ok, "detail": detail}))
    };
    // Which nested tools are listed, and the on-demand switch on the test's own store.
    let stored = Arc::clone(&api);
    let proxy = move |Json(body): Json<Value>| async move {
        let servers = body["servers"].as_object().cloned().unwrap_or_default();
        registry::rebuild(body["manifests"].as_array().map(Vec::as_slice).unwrap_or_default());
        let hidden = bridge_proxy::on_demand_server_ids(&servers);
        let tools = body["tools"].as_array().cloned().unwrap_or_default();
        let mut out = json!({
            "hidden": hidden.iter().collect::<std::collections::BTreeSet<_>>(),
            "listed": bridge_proxy::listed_tools(tools, &hidden).iter().map(bridge_proxy::proxy_row).collect::<Vec<_>>(),
        });
        if let (Some(sid), Ok(store)) = (body["set"].as_str(), stored.repos.store().await) {
            out["set"] = bridge_proxy::set_server_on_demand(store, sid, body["on_demand"] != false).await;
            out["stored"] = json!(crate::store::misc::mcp_servers_get(store).await.unwrap_or_default());
        }
        Json(out)
    };
    // One Epic call as the calls Unreal accepts.
    let epic_array = |Json(body): Json<Value>| async move { Json(json!(epic_array_set::expand_epic_call(body["mcp_tool"].as_str().unwrap_or_default(), &body["args"]))) };
    // The login PATH for a test's own home and PATH, and a stdio block made runnable.
    let login = |Json(body): Json<Value>| async move {
        let out = tokio::task::spawn_blocking(move || {
            let home = body["home"].as_str().map(std::path::PathBuf::from);
            json!({
                "dirs": login_path::login_dirs(home.as_deref()),
                "path": login_path::login_path(body["path"].as_str(), home.as_deref()),
                "block": body.get("block").map(login_path::posix_stdio_block),
            })
        });
        Json(out.await.unwrap_or_default())
    };
    // The catalog's pure parts over what a test hands in.
    let catalogued = |Json(body): Json<Value>| async move {
        let names = |key: &str| body["observed"][key].as_array().into_iter().flatten().map(crate::store::pyjson::pystr).collect();
        let observed = body["observed"].is_object().then(|| catalog::Observed {
            servers: body["observed"]["servers"].as_array().cloned().unwrap_or_default(),
            inventories: serde_json::from_value(body["observed"]["inventories"].clone()).unwrap_or_default(),
            failures: names("failures"),
            http_failures: names("http_failures"),
            connected: names("connected"),
            complete: body["observed"]["complete"] == true,
        });
        let set = |key: &str| body["plugins"][key].as_array().into_iter().flatten().map(crate::store::pyjson::pystr).collect();
        let plugins = catalog::Plugins { plan: set("plan"), destructive: set("destructive"), groups: body["plugins"]["groups"].as_array().cloned().unwrap_or_default() };
        registry::rebuild(body["manifests"].as_array().map(Vec::as_slice).unwrap_or_default());
        let tools = body["tools"].as_object().cloned().unwrap_or_default();
        let identities: Vec<String> = body["identities"].as_array().into_iter().flatten().map(|v| catalog::diagnostic_identity(v.as_str().unwrap_or_default())).collect();
        Json(json!({
            "parameters": catalog::schema_parameters(&body["schema"]),
            "identities": identities,
            "report": body.get("mode").map(|m| catalog::diagnostics_report(observed, body["server_id"].as_str().unwrap_or_default(), m.as_str().unwrap_or("agent"))),
            "catalog": body.get("page").map(|page| catalog::catalog_from_tools(page, &tools, &plugins)),
            "caps": body.get("full").map(|full| catalog::caps_catalog(full, body["installed"].as_array().map(Vec::as_slice).unwrap_or_default())),
            "host_only": body["host_only"].as_array().into_iter().flatten().map(|n| catalog::is_host_only_tool(n.as_str().unwrap_or_default())).collect::<Vec<_>>(),
        }))
    };
    // The lean `tools/list` over given rows, and what the tool server registers.
    let lean = |Json(body): Json<Value>| async move {
        let names = |key: &str| body[key].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(String::from)).collect::<std::collections::HashSet<_>>();
        let rows = |key: &str| body[key].as_array().cloned().unwrap_or_default();
        registry::rebuild(body["manifests"].as_array().map(Vec::as_slice).unwrap_or_default());
        let registered = plugin_gate::registered(rows("plugin_rows"), rows("nested"), &body["servers"].as_object().cloned().unwrap_or_default(), &rows("manifest"));
        Json(json!({
            "schema": plugin_gate::lean_schema(&body["schema"], body["optional"] == true),
            "listed": plugin_gate::listed(rows("tools"), &names("plugin_tools"), body["strict"] == true),
            "registered": registered,
        }))
    };
    server::router(api).merge(
        Router::new()
            .route("/__rs/mcp/lean", post(lean))
            .route("/__rs/mcp/catalog", post(catalogued))
            .route("/__rs/mcp/epic_array", post(epic_array))
            .route("/__rs/mcp/login_path", post(login))
            .route("/__rs/mcp/proxy", post(proxy))
            .route("/__rs/mcp/ide_probe", post(probe))
            .route("/__rs/mcp/limit", post(limit))
            .route("/__rs/mcp/nested", post(nested))
            .route("/__rs/mcp/gate", post(gate))
            .route("/__rs/mcp/dispatch", post(dispatched))
            .route("/__rs/mcp/publish", post(publish)),
    )
}
