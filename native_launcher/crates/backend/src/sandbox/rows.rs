//! `sandbox_rows(cursor, limit, kind)` (S8.7): the dashboard's resource rows, one page at a
//! time, read from the shared [`Inventory`] cache. Reading rows never probes the engine.
//!
//! A row the engine can't vouch for right now (asleep, failed probe, after a restart) reads
//! `saved` and offers only `resume`; start/stop/delete appear once a refresh succeeded.
//! The cursor is the last row id seen, so a page stays right when rows come and go.
//!
//! S8.7: [`chat_rows`] groups the containers a chat owns (label `ducky.chat`) into lone
//! containers, compose stacks, kube pods and clusters for Apps you built; [`merge_apps`]
//! adds them to today's app rows and [`stop_container`] stops one and keeps it.

use std::time::Duration;

use serde_json::{json, Value};

use super::inventory::{awake, engine_word, Inventory, Row, Snapshot};
use super::vm::{Engine, JobSpec, OperationKey, OwnerKey};

pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 500;

fn actions(snap: &Snapshot, state: &str) -> Vec<&'static str> {
    if !snap.live {
        return vec!["resume"];
    }
    match state {
        "running" => vec!["stop", "restart", "logs"],
        _ => vec!["start", "delete", "logs"],
    }
}

/// One page of rows. `kind` empty or "all" means every kind.
pub fn rows(inv: &Inventory, cursor: &str, limit: usize, kind: &str) -> Value {
    inv.touch(); // the tab is reading: keep the timer loop running
    let kind = kind.trim();
    let snaps: Vec<Snapshot> = if kind.is_empty() || kind == "all" {
        inv.snapshots()
    } else {
        match inv.snapshot(kind) {
            Some(s) => vec![s],
            None => return json!({"ok": false, "code": "bad_kind", "error": format!("No rows of kind '{kind}'.")}),
        }
    };
    let limit = if limit == 0 { DEFAULT_LIMIT } else { limit.min(MAX_LIMIT) };

    let mut all: Vec<(&Snapshot, &Row)> = snaps.iter().flat_map(|s| s.rows.iter().map(move |r| (s, r))).collect();
    all.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    let page: Vec<_> = all.iter().filter(|(_, r)| cursor.is_empty() || r.id.as_str() > cursor).take(limit + 1).collect();
    let more = page.len() > limit;
    let items: Vec<Value> = page
        .iter()
        .take(limit)
        .map(|(s, r)| {
            let state = if s.live { r.state.as_str() } else { "saved" };
            json!({
                "id": r.id, "kind": r.kind, "name": r.name, "owner_chat": r.owner_chat,
                "state": state, "engine_state": r.state, "detail": r.detail,
                "stale": s.stale, "last_seen_ms": s.last_seen_ms, "actions": actions(s, &r.state),
            })
        })
        .collect();
    let next = if more { items.last().map(|i| i["id"].clone()).unwrap_or(Value::Null) } else { Value::Null };
    let engine = snaps.first().map(|s| engine_word(&s.engine)).unwrap_or("stopped");
    let errors: Vec<Value> = snaps.iter().filter_map(|s| s.error.as_ref().map(|e| json!({"kind": s.kind, "error": e}))).collect();
    json!({
        "ok": true,
        "items": items,
        "next_cursor": next,
        "engine": engine,
        "stale": snaps.iter().any(|s| s.stale),
        "last_seen_ms": snaps.iter().filter_map(|s| s.last_seen_ms).min(),
        "errors": errors,
    })
}

// ── S8.7: containers, stacks, pods and clusters next to the apps ─────────────────────────

/// The only way a cluster stops.
pub const CLUSTER_STOP: &str = "Removing is the only way to stop a cluster.";
pub const VM_STOPPED: &str = "The sandbox VM is stopped.";

fn label<'a>(labels: &'a Value, key: &str) -> &'a str {
    labels[key].as_str().unwrap_or_default()
}

/// A health check's answer from podman's status text: `Up 3 minutes (healthy)` → true,
/// `(unhealthy)` → false, no check or still starting → None.
fn health(status: &str) -> Value {
    if status.contains("(unhealthy)") {
        json!(false)
    } else if status.contains("(healthy)") {
        json!(true)
    } else {
        Value::Null
    }
}

/// `podman ps -a --format json` as inventory rows (kind `service`). Only vetted fields
/// go into `detail`: never environment, mounts or the full label set.
pub fn parse_ps(text: &str) -> Result<Vec<Row>, String> {
    let list: Vec<Value> = serde_json::from_str(text).map_err(|e| format!("podman ps answered something unreadable: {e}"))?;
    Ok(list
        .iter()
        .map(|c| {
            let labels = &c["Labels"];
            let name = c["Names"][0].as_str().unwrap_or_default().to_string();
            let ports: Vec<u16> = c["Ports"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|p| {
                    let first = p["host_port"].as_u64().unwrap_or(0);
                    let range = p["range"].as_u64().unwrap_or(1).max(1);
                    (first..first + range).filter(|n| *n > 0 && *n <= u16::MAX as u64).map(|n| n as u16)
                })
                .collect();
            let cluster = [label(labels, "ducky.cluster"), label(labels, "io.x-k8s.kind.cluster")].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
            let detail = json!({
                "image": c["Image"], "pod": c["PodName"].as_str().unwrap_or_default(), "infra": c["IsInfra"].as_bool().unwrap_or(false),
                "ports": ports, "networks": c["Networks"].as_array().cloned().unwrap_or_default(), "created": c["Created"].as_f64().unwrap_or(0.0),
                "project": label(labels, "com.docker.compose.project"), "service": label(labels, "com.docker.compose.service"),
                "cluster": cluster, "box": !label(labels, "ducky.box").is_empty() || name.starts_with("ducky-box"),
                // For the baseline (`inventory::services`): health from the status text, restarts,
                // start time, a revision label and config-hash labels (never env or other labels).
                "health": health(c["Status"].as_str().unwrap_or_default()), "restarts": c["Restarts"].as_u64().unwrap_or(0),
                "started": c["StartedAt"].as_u64().unwrap_or(0), "revision": label(labels, "ducky.revision"),
                "config": labels.as_object().into_iter().flatten()
                    .filter(|(k, _)| k.starts_with("ducky.config.") || k.ends_with("config-hash"))
                    .map(|(k, v)| json!([k, v.as_str().unwrap_or_default()])).collect::<Vec<_>>(),
            });
            Row {
                id: c["Id"].as_str().unwrap_or(&name).to_string(),
                kind: "service".into(),
                name,
                owner_chat: label(labels, "ducky.chat").to_string(),
                state: c["State"].as_str().unwrap_or_default().to_lowercase(),
                detail: detail.to_string(),
            }
        })
        .collect())
}

struct Part {
    conv_id: String,
    kind: &'static str,
    group: String,
    service: String,
    container: String,
    image: String,
    running: bool,
    ports: Vec<u16>,
    networks: Vec<String>,
    created: f64,
}

/// Each container a chat owns, with the group it belongs to. A VM box and a pod's infra
/// container are not parts; a container with no `ducky.chat` label is nobody's.
fn parts(rows: &[Row]) -> Vec<Part> {
    rows.iter()
        .filter_map(|r| {
            let d: Value = serde_json::from_str(&r.detail).ok()?;
            if r.owner_chat.is_empty() || d["box"] == true || d["infra"] == true {
                return None;
            }
            let s = |k: &str| d[k].as_str().unwrap_or_default().to_string();
            let (kind, group, service) = if !s("cluster").is_empty() {
                ("cluster", s("cluster"), r.name.clone())
            } else if !s("project").is_empty() {
                ("stack", s("project"), s("service"))
            } else if !s("pod").is_empty() {
                let pod = s("pod");
                let service = r.name.strip_prefix(&format!("{pod}-")).unwrap_or(&r.name).to_string();
                ("kube", pod, service)
            } else {
                ("container", r.name.clone(), String::new())
            };
            Some(Part {
                conv_id: r.owner_chat.clone(),
                kind,
                group,
                service,
                container: r.name.clone(),
                image: s("image"),
                running: r.state == "running",
                ports: d["ports"].as_array().into_iter().flatten().filter_map(|p| p.as_u64().map(|n| n as u16)).collect(),
                networks: d["networks"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(String::from)).collect(),
                created: d["created"].as_f64().unwrap_or(0.0),
            })
        })
        .collect()
}

/// The chat rows the Apps menu and the tab list (`vm::chat_rows`): one per lone container,
/// compose stack, kube pod or cluster. Read from the shared cache, so it never runs Podman.
/// `running` is null unless the cache holds a current observation.
pub fn chat_rows(inv: &Inventory) -> Vec<Value> {
    let Some(snap) = inv.snapshot("service") else { return Vec::new() };
    let mut groups: Vec<(String, &'static str, String, Vec<Part>)> = Vec::new();
    for part in parts(&snap.rows) {
        match groups.iter_mut().find(|(c, k, g, _)| *c == part.conv_id && *k == part.kind && *g == part.group) {
            Some(group) => group.3.push(part),
            None => groups.push((part.conv_id.clone(), part.kind, part.group.clone(), vec![part])),
        }
    }
    groups
        .into_iter()
        .map(|(conv_id, kind, name, parts)| {
            let mut ports: Vec<u16> = parts.iter().flat_map(|p| p.ports.clone()).collect();
            ports.sort_unstable();
            ports.dedup();
            let mut networks: Vec<String> = parts.iter().flat_map(|p| p.networks.clone()).collect();
            networks.sort();
            networks.dedup();
            let up = parts.iter().any(|p| p.running);
            let lone = kind == "container";
            let services: Vec<Value> = if lone {
                Vec::new()
            } else {
                parts
                    .iter()
                    .map(|p| json!({"name": p.service, "container": p.container, "image": p.image, "running": if snap.live { json!(p.running) } else { Value::Null }, "ports": p.ports}))
                    .collect()
            };
            json!({
                "conv_id": conv_id, "name": name, "kind": kind,
                "running": if snap.live { json!(up) } else { Value::Null },
                "state": if !snap.live { "saved" } else if up { "running" } else { "stopped" },
                // Published ports are bound to 127.0.0.1 in the VM and forwarded: all open.
                "ports": ports, "open_ports": ports, "services": services, "networks": networks,
                "launched": parts.iter().map(|p| p.created).fold(f64::MAX, f64::min),
                "container": if lone { parts[0].container.clone() } else { String::new() },
                "image": if lone { parts[0].image.clone() } else { String::new() },
                "stale": snap.stale, "last_seen_ms": snap.last_seen_ms,
            })
        })
        .collect()
}

/// The same rows per container, for the Logs pane (`vm::logs::find`).
pub fn container_rows(inv: &Inventory) -> Vec<super::vm::logs::ContainerRow> {
    let Some(snap) = inv.snapshot("service") else { return Vec::new() };
    parts(&snap.rows)
        .into_iter()
        .map(|p| super::vm::logs::ContainerRow { conv_id: p.conv_id, kind: p.kind.into(), name: p.group, service: p.service, container: p.container, running: snap.live && p.running })
        .collect()
}

/// `apps`' list: today's rows (`kind: "app"`) plus the chat rows with their chat titles,
/// running first, then newest.
pub fn merge_apps(apps: Vec<Value>, extra: Vec<Value>, title: impl Fn(&str) -> String) -> Vec<Value> {
    let mut out: Vec<Value> = apps
        .into_iter()
        .map(|mut app| {
            if app["kind"].is_null() {
                app["kind"] = json!("app");
            }
            app
        })
        .collect();
    out.extend(extra.into_iter().map(|mut row| {
        row["chat"] = json!(title(row["conv_id"].as_str().unwrap_or_default()));
        row
    }));
    out.sort_by(|a, b| {
        let key = |r: &Value| (r["running"] != true, -r["launched"].as_f64().unwrap_or_default());
        key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal)
    });
    out
}

/// The VM command that stops (and keeps) a row of `kind`.
pub fn stop_job(kind: &str, name: &str) -> Result<JobSpec, String> {
    let (program, args): (&str, Vec<&str>) = match kind {
        "stack" => ("docker-compose", vec!["-p", name, "stop"]),
        "kube" => ("podman", vec!["pod", "stop", name]),
        "container" => ("podman", vec!["stop", name]),
        "cluster" => return Err(CLUSTER_STOP.into()),
        other => return Err(format!("A {other} can't be stopped here.")),
    };
    Ok(JobSpec { program: program.into(), args: args.into_iter().map(String::from).collect(), cwd: None, env: Vec::new(), timeout: Duration::from_secs(60) })
}

/// `sandbox_stop_container(conv_id, name)`: stops the chat's own row and keeps it. The row
/// comes from the chat's rows, never from the caller's text; a sleeping VM is not woken.
pub fn stop_container(inv: &Inventory, engine: Option<&dyn Engine>, owner: &OwnerKey, conv_id: &str, name: &str, op: &OperationKey) -> Value {
    let Some(row) = chat_rows(inv).into_iter().find(|r| r["conv_id"] == conv_id && r["name"] == name) else {
        return json!({"ok": false, "code": "not_found", "error": format!("No container, stack or cluster '{name}' in this chat.")});
    };
    let kind = row["kind"].as_str().unwrap_or_default();
    let job = match stop_job(kind, name) {
        Ok(job) => job,
        Err(why) => return json!({"ok": false, "code": "unsupported", "error": why}),
    };
    let Some(engine) = engine.filter(|e| awake(&e.state())) else {
        return json!({"ok": false, "code": "disconnected", "error": VM_STOPPED});
    };
    match engine.run(op, owner, &job) {
        Ok(done) if done.exit_code == 0 => {
            inv.invalidate(Some("service"));
            json!({"ok": true, "name": name, "kind": kind, "stopped": true})
        }
        Ok(done) => json!({"ok": false, "code": "unknown", "error": String::from_utf8_lossy(&done.stderr).trim().to_string()}),
        Err(e) => json!({"ok": false, "code": "unknown", "error": format!("{e:?}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::inventory::tests::setup;
    use crate::sandbox::vm::{EngineState, FakeEngine};

    const PS: &str = r#"[
      {"Id":"a1","Names":["shop-web-1"],"Image":"node:22","State":"running","Created":1700000300,
       "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"web"},
       "Ports":[{"host_ip":"127.0.0.1","container_port":80,"host_port":8080,"range":1,"protocol":"tcp"}],"Networks":["shop_default"]},
      {"Id":"a2","Names":["shop-db-1"],"Image":"postgres:16","State":"running","Created":1700000200,
       "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"db","DB_PASSWORD":"hunter2"},
       "Ports":[],"Networks":["shop_default"]},
      {"Id":"a3","Names":["shop-cache-1"],"Image":"redis:7","State":"exited","Created":1700000100,
       "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"cache"},"Ports":[],"Networks":["shop_default"]},
      {"Id":"b1","Names":["api"],"Image":"python:3.12","State":"exited","Created":1700000400,"Labels":{"ducky.chat":"chat-b"},
       "Ports":[{"host_port":9000,"range":2}],"Networks":["podman"]},
      {"Id":"c0","Names":["blog-pod-infra"],"Image":"pause","State":"running","PodName":"blog-pod","IsInfra":true,"Labels":{"ducky.chat":"chat-a"}},
      {"Id":"c1","Names":["blog-pod-wp"],"Image":"wordpress","State":"running","PodName":"blog-pod","Created":1700000500,"Labels":{"ducky.chat":"chat-a"}},
      {"Id":"d1","Names":["dev-control-plane"],"Image":"kindest/node","State":"running","Created":1700000600,"Labels":{"ducky.chat":"chat-a","io.x-k8s.kind.cluster":"dev"}},
      {"Id":"e1","Names":["ducky-box-chat-a"],"Image":"ducky-box","State":"running","Labels":{"ducky.chat":"chat-a","ducky.box":"1"}},
      {"Id":"f1","Names":["someone-elses"],"Image":"x","State":"running","Labels":{}}
    ]"#;

    fn loaded(engine: EngineState) -> (std::sync::Arc<Inventory>, std::sync::Arc<crate::sandbox::inventory::tests::FakeProbe>) {
        let (inv, probe, _) = setup(engine, 0);
        *probe.rows.lock().unwrap() = parse_ps(PS).unwrap();
        inv.refresh("service");
        (inv, probe)
    }

    fn find<'a>(rows: &'a [Value], name: &str) -> &'a Value {
        rows.iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("no row {name}"))
    }

    #[test]
    fn rows_are_grouped_from_sample_podman_ps_json() {
        let (inv, _) = loaded(EngineState::Ready);
        let rows = chat_rows(&inv);
        let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names.len(), 4, "{names:?}");
        assert_eq!(find(&rows, "shop")["kind"], "stack");
        assert_eq!(find(&rows, "blog-pod")["kind"], "kube");
        assert_eq!(find(&rows, "blog-pod")["services"][0]["name"], "wp");
        assert_eq!(find(&rows, "dev")["kind"], "cluster");
        let api = find(&rows, "api");
        assert_eq!((api["kind"].as_str(), api["conv_id"].as_str(), api["running"].as_bool()), (Some("container"), Some("chat-b"), Some(false)));
        assert_eq!(api["ports"], json!([9000, 9001]));
        assert_eq!(api["container"], "api");
        assert_eq!(api["image"], "python:3.12");
        assert!(!rows.iter().any(|r| r.to_string().contains("hunter2")), "labels never leave");
    }

    #[test]
    fn a_stacks_services_are_listed() {
        let (inv, _) = loaded(EngineState::Ready);
        let shop = chat_rows(&inv).into_iter().find(|r| r["name"] == "shop").unwrap();
        assert_eq!(shop["running"], true);
        assert_eq!(shop["services"].as_array().unwrap().len(), 3);
        assert_eq!(shop["services"][0], json!({"name": "web", "container": "shop-web-1", "image": "node:22", "running": true, "ports": [8080]}));
        assert_eq!(shop["services"][2]["running"], false);
        assert_eq!(shop["ports"], json!([8080]));
        assert_eq!(shop["open_ports"], shop["ports"]);
        assert_eq!(shop["networks"], json!(["shop_default"]));
        assert_eq!(shop["launched"], 1700000100.0);
        let logs = container_rows(&inv);
        assert!(crate::sandbox::vm::logs::find(&logs, "chat-a", "stack", "shop", "db").is_ok());
    }

    #[test]
    fn a_vm_box_is_not_a_row() {
        let (inv, _) = loaded(EngineState::Ready);
        let all = serde_json::to_string(&chat_rows(&inv)).unwrap();
        assert!(!all.contains("ducky-box"));
        assert!(!all.contains("blog-pod-infra"));
        assert!(!all.contains("someone-elses"));
    }

    #[test]
    fn no_podman_call_when_the_machine_is_stopped() {
        let (inv, probe) = loaded(EngineState::Sleeping);
        let engine = FakeEngine::sleeping();
        for _ in 0..5 {
            chat_rows(&inv);
            inv.refresh("service");
        }
        assert_eq!(probe.calls(), 0);
        let out = stop_container(&inv, Some(&engine), &OwnerKey::new("chat-a", "box"), "chat-a", "shop", &OperationKey("s".into()));
        assert_eq!(out["code"], "not_found", "never listed: nothing to stop");
        assert_eq!((engine.starts(), engine.executions()), (0, 0));
    }

    #[test]
    fn stop_maps_to_the_right_command_per_kind() {
        let cmd = |kind: &str| stop_job(kind, "x").map(|j| format!("{} {}", j.program, j.args.join(" "))).unwrap();
        assert_eq!(cmd("stack"), "docker-compose -p x stop");
        assert_eq!(cmd("kube"), "podman pod stop x");
        assert_eq!(cmd("container"), "podman stop x");
        let (inv, probe) = loaded(EngineState::Ready);
        let engine = FakeEngine::ready();
        let owner = OwnerKey::new("chat-a", "box");
        let out = stop_container(&inv, Some(&engine), &owner, "chat-a", "shop", &OperationKey("s1".into()));
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(engine.executions(), 1);
        assert!(inv.snapshot("service").unwrap().stale, "a stop invalidates the list");
        let other = stop_container(&inv, Some(&engine), &owner, "chat-a", "api", &OperationKey("s2".into()));
        assert_eq!(other["code"], "not_found", "another chat's row answers like a missing one");
        assert_eq!(probe.calls(), 1);
    }

    #[test]
    fn a_cluster_is_not_stopped() {
        assert_eq!(stop_job("cluster", "dev").unwrap_err(), CLUSTER_STOP);
        let (inv, _) = loaded(EngineState::Ready);
        let engine = FakeEngine::ready();
        let out = stop_container(&inv, Some(&engine), &OwnerKey::new("chat-a", "box"), "chat-a", "dev", &OperationKey("c".into()));
        assert_eq!(out["error"], CLUSTER_STOP);
        assert_eq!(engine.executions(), 0);
    }

    #[test]
    fn the_list_is_shared_and_saved_rows_survive_offline() {
        let (inv, probe) = loaded(EngineState::Ready);
        for _ in 0..10 {
            chat_rows(&inv);
            container_rows(&inv);
        }
        assert_eq!(probe.calls(), 1, "every reader shares one listing");
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        inv.set_engine(EngineState::Sleeping);
        let rows = chat_rows(&inv);
        assert_eq!(rows.len(), 4);
        let shop = find(&rows, "shop");
        assert!(shop["running"].is_null(), "no current observation: neither running nor stopped");
        assert_eq!(shop["state"], "saved");
        assert!(shop["services"][0]["running"].is_null());
        let engine = FakeEngine::sleeping();
        let out = stop_container(&inv, Some(&engine), &OwnerKey::new("chat-a", "box"), "chat-a", "shop", &OperationKey("s".into()));
        assert_eq!(out["error"], VM_STOPPED);
        assert_eq!(engine.starts(), 0);
        let merged = merge_apps(vec![json!({"conv_id": "chat-a", "name": "ducky-ui-dev", "running": true, "launched": 1.0})], rows, |c| format!("title of {c}"));
        assert_eq!(merged[0]["name"], "ducky-ui-dev");
        assert_eq!(merged[0]["kind"], "app");
        assert_eq!(merged[1]["name"], "dev", "then newest first");
        assert_eq!(merged[1]["chat"], "title of chat-a");
    }


    #[test]
    fn pages_100_rows_by_cursor_without_probing() {
        let (inv, probe, _) = setup(EngineState::Ready, 100);
        inv.refresh("service");
        let first = rows(&inv, "", 40, "");
        assert_eq!(first["items"].as_array().unwrap().len(), 40);
        let cursor = first["next_cursor"].as_str().unwrap().to_string();
        let second = rows(&inv, &cursor, 40, "service");
        assert_eq!(second["items"][0]["id"], "svc-040");
        let last = rows(&inv, "svc-079", 40, "service");
        assert_eq!(last["items"].as_array().unwrap().len(), 20);
        assert!(last["next_cursor"].is_null());
        assert_eq!(probe.calls(), 1);
        assert_eq!(first["items"][0]["actions"][0], "stop");
        assert_eq!(rows(&inv, "", 10, "boats")["code"], "bad_kind");
    }

    #[test]
    fn a_sleeping_engine_shows_saved_rows_with_resume() {
        let (inv, probe, _) = setup(EngineState::Ready, 2);
        inv.refresh("service");
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        inv.set_engine(EngineState::Sleeping);
        let out = rows(&inv, "", 0, "");
        assert_eq!(out["engine"], "sleeping");
        assert_eq!(out["items"][0]["state"], "saved");
        assert_eq!(out["items"][0]["actions"], json!(["resume"]));
        assert_eq!(out["stale"], true);
        assert!(out["last_seen_ms"].is_u64());
    }
}
