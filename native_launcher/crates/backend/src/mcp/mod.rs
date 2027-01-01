//! The MCP server agents connect to ([`server`]), the gates around a Rust tool's call
//! ([`gates`]), its calls' time limits ([`limits`]), the app's own channel for agents' relays
//! ([`frames`]), its link to the Python tool server ([`passthrough`]) and the nested MCP servers it calls ([`nested`]). Its panel methods
//! are the IDE setup ([`ide`]: the `uefn` entry in each IDE's MCP config).
//!
//! A tool in `crate::tools::table()` runs here; any other passes through to Python.

#[cfg(test)]
pub mod antivirus_stand_in;
pub mod bridge_proxy;
pub mod catalog;
pub mod dispatch;
pub mod epic;
pub mod epic_array_set;
pub mod epic_catalog;
pub mod frames;
pub mod gates;
pub mod ide;
pub mod limits;
pub mod login_path;
pub mod nested;
pub mod passthrough;
pub mod plugin_gate;
pub mod pushes;
pub mod registry;
pub mod server;
pub mod servers;
pub mod stall;
pub mod stdio;

use std::collections::HashMap;
use std::sync::Arc;

use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method};

/// Why an answer that came can't be read. Never "not running" or "nothing answered": the other
/// side is there and got the request.
pub const UNREADABLE: &str = "its answer arrived damaged or was cut off (an antivirus that scans local traffic, like AVG or Avast, can cause this)";

/// The words for an answer of a program on this PC whose body failed with `error`.
pub fn unreadable(error: &reqwest::Error) -> String {
    if error.is_timeout() { error.to_string() } else { format!("{UNREADABLE}: {error}") }
}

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
    let served = Arc::clone(&api);
    let publish = move |Json(body): Json<Value>| async move {
        let done = server::start(body["origin"].as_str().unwrap_or_default(), &served).await;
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
    // The live catalog's pure parts over the answers a test hands in.
    let epic_live = |Json(body): Json<Value>| async move {
        let toolsets = epic_catalog::toolset_names(body["listed"].as_str().unwrap_or_default());
        let catalog = epic_catalog::tools_of(body["described"].as_str().unwrap_or_default(), &toolsets);
        let (fixed, close) = epic_catalog::resolve(&catalog, &body["args"]);
        let meta = body["meta"].as_array().cloned().unwrap_or_default();
        let calls: Vec<Value> = epic_catalog::describe_calls(&meta, &toolsets).into_iter().map(|(n, a, s)| json!([n, a, s])).collect();
        let filled = epic_catalog::fill_toolset(&catalog, &body["args"]);
        Json(json!({"toolsets": toolsets, "catalog": catalog, "resolve": [fixed, close], "describe": calls, "fill": filled}))
    };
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
    // The servers store's pure parts over given rows, and its saves on the test's own store.
    let kept = Arc::clone(&api);
    let stored_servers = move |Json(body): Json<Value>| async move {
        let servers = body["servers"].as_object().cloned().unwrap_or_default();
        let catalog = body["catalog"].as_array().cloned().unwrap_or_default();
        let found = |sid: &str| servers::bundled_entry(&catalog, sid);
        let keys = body["secrets"].as_object().cloned().unwrap_or_default();
        let secret = |name: &str| keys.get(name).map(crate::store::pyjson::pystr).unwrap_or_default();
        let mut healed = servers.clone();
        let messages = servers::heal_conflicts(&mut healed);
        let (ensured, changed) = servers::ensure(Some(servers.clone()), &catalog);
        let (first, _) = servers::ensure(None, &catalog);
        let strs = |key: &str| body[key].as_array().into_iter().flatten().map(crate::store::pyjson::pystr).collect::<Vec<_>>();
        let mut out = json!({
            "binds": strs("urls").iter().map(|u| servers::http_bind_key(u)).collect::<Vec<_>>(),
            "conflicts": servers::find_conflicts(&servers),
            "save_error": servers::conflict_save_error(&servers::find_conflicts(&servers)),
            "healed": {"servers": healed, "messages": messages},
            "messages": servers.keys().map(|sid| (sid.clone(), json!(servers::conflict_message(sid, &servers, true)))).collect::<Map<_, _>>(),
            "rows": servers::rows(&servers, &found, "PATH"),
            "ensured": {"servers": ensured, "changed": changed}, "first": first,
            "manifests": servers.iter().map(|(sid, b)| (sid.clone(), servers::manifest_from_block(sid, b, found(sid).as_ref()))).collect::<Map<_, _>>(),
            "masks": strs("masks").iter().map(|m| servers::mask(m)).collect::<Vec<_>>(),
            "names": body["names"].as_array().into_iter().flatten().map(|p| servers::secret_name_for(p[0].as_str().unwrap_or_default(), p[1].as_str().unwrap_or_default())).collect::<Vec<_>>(),
            "resolved": body.get("manifest").map(|m| match servers::resolve_server_block(m, &secret) { Ok(v) => json!({"ok": v}), Err(e) => json!({"error": e}) }),
            "validated": body.get("config").map(|c| match servers::validate_config(c, body["resolve"] != false) { Ok(v) => json!({"ok": v}), Err(e) => json!({"error": e}) }),
            "view": body.get("view").map(|m| servers::connection_view("srv", Some(m), &secret).unwrap_or_else(|e| json!({"error": e}))),
            "plan": body.get("plan").map(|p| {
                let args: Vec<String> = p["args"].as_array().into_iter().flatten().map(crate::store::pyjson::pystr).collect();
                let values = p["values"].as_array().cloned().unwrap_or_default();
                let s = |k: &str| p[k].as_str().unwrap_or_default().to_string();
                match servers::plan_connection("srv", p["manifest"].clone(), &s("transport"), &s("url"), &s("command"), &args, &values) {
                    Ok((manifest, keys)) => json!({"manifest": manifest, "keys": keys}),
                    Err(answer) => json!({"answer": answer}),
                }
            }),
        });
        if let (Some(op), Ok(store)) = (body["op"].as_str(), kept.repos.store().await) {
            let a = &body["args"];
            let s = |k: &str| a[k].as_str().unwrap_or_default().to_string();
            let done = match op {
                "replace" => crate::store::misc::mcp_servers_replace(store, servers.clone()).await.map(|_| Value::Null).map_err(|e| e.0),
                "list" => servers::list(store).await.map(Value::from),
                "set_enabled" => servers::set_enabled(store, &s("id"), a["enabled"] == true).await,
                "create" => servers::create(store, &s("id"), &s("label"), &s("description"), &s("command"), &a["args"], &a["env"], &s("tool_prefix"), &a["intents"], &s("transport"), &s("url"), &a["headers"]).await.map(|_| Value::Null),
                "delete" => servers::delete(store, &s("id")).await.map(Value::from),
                _ => Err(format!("unknown op {op}")),
            };
            out["op"] = match done {
                Ok(v) => json!({"ok": v}),
                Err(e) => json!({"error": e}),
            };
            out["stored"] = json!(crate::store::misc::mcp_servers_get(store).await.unwrap_or_default());
        }
        Json(out)
    };
    // Epic's probe decisions and words over what a test hands in.
    let epic_probe = |Json(body): Json<Value>| async move {
        let list = |key: &str| body[key].as_array().cloned().unwrap_or_default();
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let decided: Vec<Value> = list("decide").iter().map(|d| {
            let answers = d["answers"].as_object().cloned().unwrap_or_default();
            epic::decide(&s(&d["expected"]), &s(&d["uefn"]), d["enabled"] == true, &mut |url| answers.get(url).and_then(|a| a.as_str().map(String::from)))
        }).collect();
        let roots: Vec<String> = list("roots").iter().map(s).collect();
        let expected = tokio::task::spawn_blocking(move || roots.iter().map(|r| epic::expected_editor(r)).collect::<Vec<_>>()).await.unwrap_or_default();
        Json(json!({
            "decided": decided,
            "steps": list("steps").iter().map(|a| epic::blocked_steps(&s(&a[0]), &s(&a[1]), &s(&a[2]), a[3].as_u64().unwrap_or(0) as u16, &s(&a[4]))).collect::<Vec<_>>(),
            "editors": list("processes").iter().map(|p| epic::editor_of_process(&s(p))).collect::<Vec<_>>(),
            "labels": list("processes").iter().map(|p| epic::editor_label(&s(p))).collect::<Vec<_>>(),
            "host_ports": list("urls").iter().map(|u| epic::host_port(&s(u))).collect::<Vec<_>>(),
            "with_port": list("urls").iter().map(|u| epic::with_port(&s(u), 8001)).collect::<Vec<_>>(),
            "uefn_urls": list("urls").iter().map(|u| epic::uefn_url(&s(u))).collect::<Vec<_>>(),
            "mutating": list("tools").iter().map(|t| epic::epic_tool_mutating(&s(&t[0]), &t[1])).collect::<Vec<_>>(),
            "expected": expected,
        }))
    };
    // A stdio server a test names, run through the pool (it starts a program: test backends only).
    let stdio_server = |Json(body): Json<Value>| async move {
        let hints: Vec<String> = body["hints"].as_array().into_iter().flatten().map(|h| stdio::hint_for_connect_error(h[0].as_str().unwrap_or_default(), h[1].as_str().unwrap_or_default())).collect();
        if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
            return Json(json!({"hints": hints}));
        }
        let (server, manifest, block) = (body["server"].as_str().unwrap_or_default(), &body["manifest"], &body["block"]);
        let pair = |r: Result<Vec<Value>, String>| match r {
            Ok(tools) => json!({"ok": tools}),
            Err(e) => json!({"error": e}),
        };
        let out = match body["op"].as_str().unwrap_or_default() {
            "list" => pair(stdio::pool().list_tools(server, manifest, block).await),
            "list_live" => pair(stdio::pool().list_live(server, manifest, block).await),
            "call" => match stdio::pool().call_tool(server, block, body["tool"].as_str().unwrap_or_default(), &body["arguments"]).await {
                Ok(text) => json!({"ok": text}),
                Err(e) => json!({"error": e}),
            },
            "test" => stdio::pool().test_server(server, manifest, block).await,
            "evict" => json!(stdio::pool().evict_idle(body["max_idle"].as_f64().unwrap_or(stdio::IDLE_EVICT_S))),
            "forget" => {
                stdio::pool().forget(server);
                Value::Null
            }
            _ => Value::Null,
        };
        Json(json!({"hints": hints, "out": out, "file": stdio::inventory_file(server, manifest).map(|(p, d)| json!([p.to_string_lossy(), d]))}))
    };
    // `ship_newest`'s IDE step on the test's own homes (USERPROFILE / APPDATA).
    let ides_api = Arc::clone(&api);
    let repoint = move |Json(_body): Json<Value>| async move { Json(json!(ide::repoint_ides(&ides_api).await)) };
    server::router(api).merge(
        Router::new()
            .route("/__rs/mcp/repoint", post(repoint))
            .route("/__rs/mcp/epic", post(epic_probe))
            .route("/__rs/mcp/stdio", post(stdio_server))
            .route("/__rs/mcp/servers", post(stored_servers))
            .route("/__rs/mcp/lean", post(lean))
            .route("/__rs/mcp/catalog", post(catalogued))
            .route("/__rs/mcp/epic_array", post(epic_array))
            .route("/__rs/mcp/epic_catalog", post(epic_live))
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
