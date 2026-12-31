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
use super::vm::{Engine, EngineState, JobSpec, OperationKey, OwnerKey};

pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LIMIT: usize = 500;

fn actions(snap: &Snapshot, state: &str) -> Vec<&'static str> {
    if !snap.live {
        return vec!["resume"];
    }
    match state {
        "running" => vec!["stop", "restart", "logs"],
        // Frozen, its memory still held: not a stopped one.
        "paused" => vec!["resume", "stop", "logs"],
        _ => vec!["start", "delete", "logs"],
    }
}

/// Kinds this PC's own walls hold, next to the engine's (S9.12): a chat's sandbox and its
/// running apps. Never read from the engine.
pub const NATIVE_KINDS: &[&str] = &["sandbox", "app"];

/// A chat's sandbox as a row (`sandbox:<chat>`), tagged with its walls.
pub fn sandbox_row(conv: &str, walls: &str) -> Row {
    let detail = json!({"walls": walls}).to_string();
    Row { id: format!("sandbox:{conv}"), kind: "sandbox".into(), name: conv.into(), owner_chat: conv.into(), state: "open".into(), detail }
}

/// A running sandbox app as a row (`app:<chat>/<name>`), with its memory now and its walls.
pub fn app_row(conv: &str, name: &str, pid: u32, memory_mb: f64, walls: &str) -> Row {
    let detail = json!({"pid": pid, "memory_mb": memory_mb, "walls": walls}).to_string();
    Row { id: format!("app:{conv}/{name}"), kind: "app".into(), name: name.into(), owner_chat: conv.into(), state: "running".into(), detail }
}

/// `rows` as one snapshot per native kind: always live, no engine involved.
pub fn native_snapshots(rows: Vec<Row>) -> Vec<Snapshot> {
    NATIVE_KINDS
        .iter()
        .map(|kind| Snapshot {
            kind: kind.to_string(),
            rows: rows.iter().filter(|r| r.kind == *kind).cloned().collect(),
            engine: EngineState::Ready,
            known: true,
            stale: false,
            last_seen_ms: None,
            error: None,
            live: true,
            epoch: 0,
            revision: 0,
            changed: 0,
        })
        .collect()
}

/// This PC's sandboxes and their running apps now (blocking: the process table). Reads
/// folders and processes only; never the engine.
pub fn native_rows() -> Vec<Snapshot> {
    use super::{paths, programs, walls_tag};
    let tag = |conv: &str| walls_tag(&super::walls::level::level_for(conv));
    let mut out: Vec<Row> = paths::list_sandboxes().iter().filter_map(|s| s["conv_id"].as_str()).map(|conv| sandbox_row(conv, tag(conv))).collect();
    let running: Vec<_> = programs::all().into_iter().filter(|p| p.alive()).collect();
    if !running.is_empty() {
        let procs = crate::proc::table();
        for prog in running {
            let bytes: u64 = prog.tree(&procs).iter().filter_map(|pid| procs.get(pid)).map(|p| p.rss).sum();
            let mb = ((bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0;
            out.push(app_row(&prog.conv_id, &prog.name, prog.pid, mb, tag(&prog.conv_id)));
        }
    }
    native_snapshots(out)
}

/// The rows' generation: the newest revision that changed what any kind's rows show (0 without
/// an engine). A refresh that finds the same rows, or a read (processes, files), keeps it, so a
/// Stop picked a moment ago is not refused as stale.
pub fn generation(inv: Option<&Inventory>) -> u64 {
    inv.map_or(0, |inv| inv.snapshots().iter().map(|s| s.changed).max().unwrap_or(0))
}

/// One page of rows. `kind` empty or "all" means every kind.
pub fn rows(inv: &Inventory, cursor: &str, limit: usize, kind: &str) -> Value {
    rows_with(Some(inv), Vec::new(), cursor, limit, kind)
}

/// [`rows`] with this PC's own rows (`native`, [`native_rows`]) after the engine's; no
/// inventory (no engine set up): the native rows alone.
pub fn rows_with(inv: Option<&Inventory>, native: Vec<Snapshot>, cursor: &str, limit: usize, kind: &str) -> Value {
    if let Some(inv) = inv {
        inv.touch(); // the tab is reading: keep the timer loop running
    }
    let kind = kind.trim();
    let every = kind.is_empty() || kind == "all";
    let mut snaps: Vec<Snapshot> = match inv {
        Some(inv) if every => inv.snapshots(),
        Some(inv) => inv.snapshot(kind).into_iter().collect(),
        None => Vec::new(),
    };
    let known = !snaps.is_empty() || NATIVE_KINDS.contains(&kind) || (inv.is_none() && super::inventory::KINDS.contains(&kind));
    if !every && !known {
        return json!({"ok": false, "code": "bad_kind", "error": format!("No rows of kind '{kind}'.")});
    }
    let engine = snaps.first().map(|s| engine_word(&s.engine)).unwrap_or("stopped");
    snaps.extend(native.into_iter().filter(|s| every || s.kind == kind));
    let limit = if limit == 0 { DEFAULT_LIMIT } else { limit.min(MAX_LIMIT) };

    let mut all: Vec<(&Snapshot, &Row)> = snaps.iter().flat_map(|s| s.rows.iter().map(move |r| (s, r))).filter(|(_, r)| !ducky_own(r)).collect();
    all.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    let page: Vec<_> = all.iter().filter(|(_, r)| cursor.is_empty() || r.id.as_str() > cursor).take(limit + 1).collect();
    let more = page.len() > limit;
    let items: Vec<Value> = page
        .iter()
        .take(limit)
        .map(|(s, r)| {
            let state = if s.live { r.state.as_str() } else { "saved" };
            let native = NATIVE_KINDS.contains(&r.kind.as_str());
            // Native rows have no engine buttons; Details (`sandbox_inspect`) reads them.
            let mut acts = if native { Vec::new() } else { actions(s, &r.state) };
            // An image run is one-shot (`sandbox_action` refuses these): no Start, no Restart.
            if crate::sandbox::vm::run_image::is_run_name(&r.name) {
                acts.retain(|a| !matches!(*a, "start" | "restart"));
            }
            let mut item = json!({
                // The view reads `conv_id`; `owner_chat` alone grouped every row under the
                // open chat and lost Logs of another chat's container (S9.23 rerun 5).
                "id": r.id, "kind": r.kind, "name": r.name, "owner_chat": r.owner_chat, "conv_id": r.owner_chat,
                "state": state, "engine_state": r.state, "detail": r.detail,
                "stale": s.stale, "last_seen_ms": s.last_seen_ms, "actions": acts,
            });
            if native {
                let detail: Value = serde_json::from_str(&r.detail).unwrap_or_default();
                for key in ["walls", "memory_mb"] {
                    if !detail[key].is_null() {
                        item[key] = detail[key].clone();
                    }
                }
            }
            item
        })
        .collect();
    let next = if more { items.last().map(|i| i["id"].clone()).unwrap_or(Value::Null) } else { Value::Null };
    let errors: Vec<Value> = snaps.iter().filter_map(|s| s.error.as_ref().map(|e| json!({"kind": s.kind, "error": e}))).collect();
    json!({
        "ok": true,
        "items": items,
        "next_cursor": next,
        // What the tab sends back with a row action: the stop guard compares the same number
        // (`row_actions_with`). Missing, every action sent null (S9.23 rerun 3).
        "generation": generation(inv),
        "engine": engine,
        "stale": snaps.iter().any(|s| s.stale),
        "last_seen_ms": snaps.iter().filter_map(|s| s.last_seen_ms).min(),
        "errors": errors,
    })
}

// ── S8.7: containers, stacks, pods and clusters next to the apps ─────────────────────────

/// Where a cluster's row stops: Stop there keeps its work, Remove deletes it.
pub const CLUSTER_STOP: &str = "Stop or remove a cluster on its Kubernetes page.";
pub const VM_STOPPED: &str = "The sandbox VM is stopped.";

fn label<'a>(labels: &'a Value, key: &str) -> &'a str {
    labels[key].as_str().unwrap_or_default()
}

/// A health check's answer from podman's status text, for compose and lone containers alike:
/// `Up 3 minutes (healthy)` → `"healthy"`, `(unhealthy)` → `"unhealthy"`, `(starting)` or
/// `(health: starting)` → `"starting"`, no check → null.
fn health(status: &str) -> Value {
    if status.contains("(unhealthy)") {
        json!("unhealthy")
    } else if status.contains("(healthy)") {
        json!("healthy")
    } else if status.contains("starting)") {
        json!("starting")
    } else {
        Value::Null
    }
}

/// A container's networks for the tab: each with the names other containers on it reach this
/// one by. Compose gives a service its service name and its container name; a lone container
/// is reached by its name.
// ponytail: derived from the labels `podman ps` already lists (it shows no aliases); an
// inspect per row would name custom `aliases:` too, at one engine call each.
fn network_details(c: &Value, name: &str, service: &str) -> Vec<Value> {
    let aliases: Vec<&str> = if service.is_empty() { vec![name] } else { vec![service, name] };
    c["Networks"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|network| json!({"name": network, "aliases": aliases})).collect()
}

/// The ports the container listens on inside (`container_port`), published or not.
fn container_ports(c: &Value) -> Vec<u64> {
    let mut ports: Vec<u64> = c["Ports"].as_array().into_iter().flatten().filter_map(|p| p["container_port"].as_u64()).filter(|p| *p > 0).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The services this one starts after, from compose's `com.docker.compose.depends_on` label
/// (`db:service_started:false,cache:service_healthy:true`).
fn depends_on(labels: &Value) -> Vec<String> {
    label(labels, "com.docker.compose.depends_on").split(',').filter_map(|d| d.split(':').next()).map(str::trim).filter(|d| !d.is_empty()).map(String::from).collect()
}

/// What an image run does, for its row (`run-5` says nothing): the first line of its
/// `sh -c <command>`, secrets out. Any other container's command stays unsaid.
fn runs(c: &Value, name: &str) -> Value {
    let words: Vec<&str> = c["Command"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    match words[..] {
        ["sh", "-c", command] if crate::sandbox::vm::run_image::is_run_name(name) => {
            let line = command.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
            json!(super::tools::agent_reads::clean(line).chars().take(RUNS_CHARS).collect::<String>())
        }
        _ => Value::Null,
    }
}
const RUNS_CHARS: usize = 160;

/// The container listing [`parse_ps`] reads. `--pod`: Podman fills `PodName` only when asked
/// (macOS's VM left it empty, so a Kubernetes file's pod listed as loose `service` rows with no
/// chat and no pod row; Windows' Podman filled it anyway).
pub const PS_ALL: [&str; 5] = ["ps", "-a", "--pod", "--format", "json"];

/// `podman ps -a --pod --format json` as inventory rows (kind `service`). Only vetted fields
/// go into `detail`: never environment, mounts or the full label set. `exit_code` and `ended`
/// (Unix seconds) are there only for one that ended.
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
            let service = label(labels, "com.docker.compose.service");
            let ended = matches!(c["State"].as_str().unwrap_or_default().to_lowercase().as_str(), "exited" | "stopped" | "dead");
            let detail = json!({
                "exit_code": c["ExitCode"].as_i64().filter(|_| ended),
                "ended": c["ExitedAt"].as_i64().filter(|at| ended && *at > 0), "runs": runs(c, &name),
                // How often a crash may be tried again (`containers::TRIES_LABEL`); 0 = not at all.
                "tries": label(labels, super::containers::TRIES_LABEL).parse::<u32>().unwrap_or(0),
                "network_details": network_details(c, &name, service), "container_ports": container_ports(c), "depends_on": depends_on(labels),
                "image": c["Image"], "pod": c["PodName"].as_str().unwrap_or_default(), "infra": c["IsInfra"].as_bool().unwrap_or(false),
                "ports": ports, "networks": c["Networks"].as_array().cloned().unwrap_or_default(), "created": c["Created"].as_f64().unwrap_or(0.0),
                "project": label(labels, "com.docker.compose.project"), "service": label(labels, "com.docker.compose.service"),
                // The name its chat gave a lone container (its own has the chat in front and may count up).
                "given": label(labels, "ducky.container"),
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

/// A stack container without `ducky.chat` (one started before stacks were labelled) gets the
/// chat the stack ledger records for its compose project (`owners`: `(project, chat)`). A
/// labelled row, and a project the ledger doesn't know, stay as they are.
pub fn with_stack_owners(rows: Vec<Row>, owners: &[(String, String)]) -> Vec<Row> {
    rows.into_iter()
        .map(|mut row| {
            if row.owner_chat.is_empty() {
                let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
                let project = detail["project"].as_str().unwrap_or_default();
                if let Some((_, chat)) = owners.iter().find(|(p, _)| !project.is_empty() && p == project) {
                    row.owner_chat = chat.clone();
                }
            }
            row
        })
        .collect()
}

/// A Kubernetes-file pod's containers without `ducky.chat` (kube play sets none) get the chat
/// that played the file, from Ducky's own record of what it played (`kube_play::pod_owners`:
/// `(pod, chat)`). A labelled row, and a pod the record doesn't know, stay as they are.
pub fn with_pod_owners(rows: Vec<Row>, owners: &[(String, String)]) -> Vec<Row> {
    rows.into_iter()
        .map(|mut row| {
            if row.owner_chat.is_empty() {
                let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
                let pod = detail["pod"].as_str().unwrap_or_default();
                if let Some((_, chat)) = owners.iter().find(|(p, _)| !pod.is_empty() && p == pod) {
                    row.owner_chat = chat.clone();
                }
            }
            row
        })
        .collect()
}

/// What Ducky's own records know and the listing doesn't: the name a rename gave a container
/// (`name_of(chat, container)`; its label keeps the first one), the names of its data volumes
/// (`volumes_of(chat, container)`; the listing has their places inside only) and why Ducky
/// stopped it (`why_of(container, started)`).
pub fn with_records(rows: Vec<Row>, name_of: &dyn Fn(&str, &str) -> Option<String>, volumes_of: &dyn Fn(&str, &str) -> Vec<String>, why_of: &dyn Fn(&str, u64) -> Option<String>) -> Vec<Row> {
    rows.into_iter()
        .map(|mut row| {
            if !row.owner_chat.is_empty() {
                let mut detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
                if let Some(name) = name_of(&row.owner_chat, &row.name) {
                    detail["given"] = json!(name);
                }
                detail["volumes"] = json!(volumes_of(&row.owner_chat, &row.name));
                // Still running: the stop is on its way, or it was started again.
                if row.state != "running" {
                    detail["stopped_why"] = json!(why_of(&row.name, detail["started"].as_u64().unwrap_or(0)));
                }
                row.detail = detail.to_string();
            }
            row
        })
        .collect()
}

/// Ducky's or Podman's own container, never a row of the tab nor a service an agent sees: a
/// pod's infra placeholder, or a sandbox's walls box (`ducky-<chat>`, the `sandbox` row
/// stands for it). Counted as a service, the box that comes up with a chat's first command
/// in macOS's VM moved every preview's neighbours: each stack start answered `preview_stale`.
pub fn ducky_own(row: &Row) -> bool {
    serde_json::from_str::<Value>(&row.detail).is_ok_and(|d| d["infra"] == true || d["box"] == true)
}

struct Part {
    id: String,
    conv_id: String,
    kind: &'static str,
    group: String,
    service: String,
    container: String,
    image: String,
    running: bool,
    paused: bool,
    exit_code: Option<i64>,
    /// `worker: restarted 2 of 5 times`, once a crash was tried again.
    tries: Option<String>,
    /// Why Ducky stopped it (`watchdog::container_reason`).
    stopped_why: Option<String>,
    volumes: Vec<String>,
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
            let (used, of) = (d["restarts"].as_u64().unwrap_or(0), d["tries"].as_u64().and_then(|n| u32::try_from(n).ok()).unwrap_or(0));
            let plain = [s("given"), service.clone(), r.name.clone()].into_iter().find(|name| !name.is_empty()).unwrap_or_default();
            Some(Part {
                id: r.id.clone(),
                conv_id: r.owner_chat.clone(),
                kind,
                group,
                service,
                container: r.name.clone(),
                image: s("image"),
                running: r.state == "running",
                paused: r.state == "paused",
                exit_code: d["exit_code"].as_i64(),
                tries: (used > 0 && of > 0).then(|| super::containers::tries_text(&plain, used, of)),
                stopped_why: d["stopped_why"].as_str().map(String::from),
                volumes: d["volumes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect(),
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
            let paused = !up && parts.iter().any(|p| p.paused);
            let mut volumes: Vec<String> = parts.iter().flat_map(|p| p.volumes.clone()).collect();
            volumes.sort();
            volumes.dedup();
            let lone = kind == "container";
            let services: Vec<Value> = if lone {
                Vec::new()
            } else {
                parts
                    .iter()
                    .map(|p| json!({"name": p.service, "container": p.container, "image": p.image, "running": if snap.live { json!(p.running) } else { Value::Null }, "paused": snap.live && p.paused, "exit_code": p.exit_code, "tries": p.tries, "volumes": p.volumes, "ports": p.ports}))
                    .collect()
            };
            // The id the tab's buttons act on (`sandbox_action`): a stack's and a pod's own ids,
            // a lone container's inventory row, a cluster's name.
            let id = match kind {
                "stack" => format!("stack:{conv_id}/{name}"),
                "kube" => format!("pod:{conv_id}/{name}"),
                "container" => parts[0].id.clone(),
                _ => name.clone(),
            };
            json!({
                // `owner_chat` as the Sandbox tab's rows name it: the same project, the same field.
                "id": id, "conv_id": conv_id, "owner_chat": conv_id, "name": name, "kind": kind,
                "running": if snap.live { json!(up) } else { Value::Null },
                "state": if !snap.live { "saved" } else if up { "running" } else if paused { "paused" } else { "stopped" },
                "exit_code": if lone { parts[0].exit_code } else { None }, "tries": if lone { parts[0].tries.clone() } else { None }, "volumes": volumes,
                // The sentence names the container it is about.
                "stopped_why": parts.iter().find_map(|p| p.stopped_why.clone()),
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

/// The ports of this PC that `chat`'s running containers publish (`""`: every chat's), from a
/// current listing only. A pod's are on its infra container too; Ducky's own box is nobody's.
pub fn published_ports(inv: &Inventory, chat: &str) -> Vec<u16> {
    let Some(snap) = inv.snapshot("service").filter(|snap| snap.live) else { return Vec::new() };
    let mut ports: Vec<u16> = snap
        .rows
        .iter()
        .filter(|r| r.state == "running" && !r.owner_chat.is_empty() && (chat.is_empty() || r.owner_chat == chat))
        .filter_map(|r| serde_json::from_str::<Value>(&r.detail).ok())
        .filter(|d| d["box"] != true)
        .flat_map(|d| d["ports"].as_array().into_iter().flatten().filter_map(|p| p.as_u64().and_then(|n| u16::try_from(n).ok())).collect::<Vec<_>>())
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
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
    fn a_paused_an_ended_and_a_retried_container_say_so() {
        let ps = r#"[
          {"Id":"p","Names":["ducky-chat-a-mail"],"Image":"m","State":"paused","ExitCode":0,"Labels":{"ducky.chat":"chat-a","ducky.container":"mail"}},
          {"Id":"e","Names":["ducky-chat-a-job"],"Image":"j","State":"exited","ExitCode":137,"Labels":{"ducky.chat":"chat-a","ducky.container":"job"}},
          {"Id":"w","Names":["ducky-chat-a-worker"],"Image":"w","State":"running","ExitCode":0,"Restarts":2,"Labels":{"ducky.chat":"chat-a","ducky.container":"worker","ducky.restart":"5"}}
        ]"#;
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        let named = |_: &str, container: &str| (container == "ducky-chat-a-mail").then(|| "post".to_string());
        let volumes = |_: &str, container: &str| if container == "ducky-chat-a-job" { vec!["pgdata".to_string()] } else { Vec::new() };
        let why = |container: &str, started: u64| (container != "ducky-chat-a-mail" && started == 0).then(|| format!("{container} was over its memory budget."));
        *probe.rows.lock().unwrap() = with_records(parse_ps(ps).unwrap(), &named, &volumes, &why);
        inv.refresh("service");
        let page = rows(&inv, "", 0, "service");
        let item = |id: &str| page["items"].as_array().unwrap().iter().find(|i| i["id"] == id).unwrap().clone();
        assert_eq!(item("p")["actions"], json!(["resume", "stop", "logs"]));
        assert!(item("p")["detail"].as_str().unwrap().contains(r#""given":"post""#), "the name a rename gave it");
        let all = chat_rows(&inv);
        assert_eq!((&find(&all, "ducky-chat-a-mail")["state"], &find(&all, "ducky-chat-a-mail")["exit_code"]), (&json!("paused"), &Value::Null));
        let job = find(&all, "ducky-chat-a-job");
        assert_eq!((&job["state"], &job["exit_code"], &job["volumes"]), (&json!("stopped"), &json!(137), &json!(["pgdata"])));
        assert_eq!(find(&all, "ducky-chat-a-worker")["tries"], "worker: restarted 2 of 5 times");
        assert_eq!(job["stopped_why"], "ducky-chat-a-job was over its memory budget.");
        assert!(item("e")["detail"].as_str().unwrap().contains("over its memory budget"), "the tab's row too");
        assert!(find(&all, "ducky-chat-a-worker")["stopped_why"].is_null(), "it runs");
    }

    #[test]
    fn a_service_row_carries_health_networks_with_aliases_container_ports_and_depends_on() {
        let ps = r#"[
          {"Id":"w","Names":["shop-web-1"],"Image":"nginx","State":"running","Status":"Up 2 minutes (healthy)",
           "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"web",
                     "com.docker.compose.depends_on":"api:service_started:false,db:service_healthy:true"},
           "Ports":[{"host_ip":"127.0.0.1","container_port":80,"host_port":8080,"range":1,"protocol":"tcp"},{"container_port":443,"host_port":0,"range":1}],
           "Networks":["shop_default","shop_back"]},
          {"Id":"d","Names":["shop-db-1"],"Image":"postgres","State":"running","Status":"Up 3 seconds (health: starting)",
           "Labels":{"ducky.chat":"chat-a","com.docker.compose.project":"shop","com.docker.compose.service":"db"},"Networks":["shop_back"]},
          {"Id":"x","Names":["api"],"Image":"python","State":"running","Status":"Up 1 hour (unhealthy)","Labels":{"ducky.chat":"chat-a"},"Networks":["podman"]},
          {"Id":"n","Names":["plain"],"Image":"busybox","State":"running","Status":"Up 1 hour","Labels":{"ducky.chat":"chat-a"}}
        ]"#;
        let rows = parse_ps(ps).unwrap();
        let d = |id: &str| -> Value { serde_json::from_str(&rows.iter().find(|r| r.id == id).unwrap().detail).unwrap() };
        let web = d("w");
        assert_eq!(web["health"], "healthy");
        assert_eq!(web["network_details"], json!([
            {"name": "shop_default", "aliases": ["web", "shop-web-1"]},
            {"name": "shop_back", "aliases": ["web", "shop-web-1"]}
        ]));
        assert_eq!(web["container_ports"], json!([80, 443]), "published or not");
        assert_eq!(web["depends_on"], json!(["api", "db"]));
        assert_eq!(d("d")["health"], "starting");
        let lone = d("x");
        assert_eq!((&lone["health"], &lone["network_details"], &lone["depends_on"]), (&json!("unhealthy"), &json!([{"name": "podman", "aliases": ["api"]}]), &json!([])), "a lone container too");
        assert_eq!((&d("n")["health"], &d("n")["network_details"], &d("n")["container_ports"]), (&Value::Null, &json!([]), &json!([])));
    }

    #[test]
    fn each_chat_row_carries_the_id_its_buttons_act_on_and_no_infra_container_is_a_row() {
        let (inv, _) = loaded(EngineState::Ready);
        let rows = chat_rows(&inv);
        let id = |name: &str| find(&rows, name)["id"].as_str().unwrap().to_string();
        assert_eq!(id("shop"), "stack:chat-a/shop");
        assert_eq!(id("blog-pod"), "pod:chat-a/blog-pod");
        assert_eq!(id("api"), "b1", "a lone container's inventory row, found by sandbox_action");
        assert_eq!(id("dev"), "dev");
        let listed = rows_with(Some(&inv), Vec::new(), "", 100, "");
        let ids: Vec<&str> = listed["items"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert!(!ids.contains(&"c0") && ids.contains(&"c1"), "the pod's container, never its infra: {ids:?}");
        assert!(!ids.contains(&"e1"), "the sandbox row stands for its box: {ids:?}");
    }

    #[test]
    fn the_listing_asks_podman_for_each_containers_pod() {
        assert!(PS_ALL.contains(&"--pod"), "without --pod, Podman leaves PodName empty: {PS_ALL:?}");
        assert!(PS_ALL.contains(&"-a") && PS_ALL.ends_with(&["--format", "json"]));
    }

    #[test]
    fn a_kube_files_pod_gets_the_chat_from_ducky_s_own_record() {
        let ps = r#"[
          {"Id":"p0","Names":["ducky-ab-web-pod-infra"],"State":"running","PodName":"ducky-ab-web-pod","IsInfra":true,"Labels":{}},
          {"Id":"p1","Names":["ducky-ab-web-pod-web"],"State":"running","PodName":"ducky-ab-web-pod","Labels":{}},
          {"Id":"q1","Names":["other-pod-x"],"State":"running","PodName":"other-pod","Labels":{}},
          {"Id":"r1","Names":["ducky-ab-web-pod-z"],"State":"running","PodName":"ducky-ab-web-pod","Labels":{"ducky.chat":"chat-z"}}
        ]"#;
        let rows = with_pod_owners(parse_ps(ps).unwrap(), &[("ducky-ab-web-pod".into(), "chat-ab".into())]);
        let owner = |id: &str| rows.iter().find(|r| r.id == id).unwrap().owner_chat.clone();
        assert_eq!((owner("p0"), owner("p1")), ("chat-ab".to_string(), "chat-ab".to_string()));
        assert_eq!(owner("q1"), "", "a pod the record doesn't know stays nobody's");
        assert_eq!(owner("r1"), "chat-z", "a label is never overwritten");
    }

    #[test]
    fn an_image_run_row_offers_no_start_or_restart() {
        let (inv, probe) = loaded(EngineState::Ready);
        let ps = r#"[{"Id":"r","Names":["ducky-chat-a-run-3"],"Image":"busybox","State":"running","Status":"Up 1 second","Labels":{"ducky.chat":"chat-a"}},
                     {"Id":"p","Names":["plain"],"Image":"busybox","State":"running","Status":"Up 1 hour","Labels":{"ducky.chat":"chat-a"}}]"#;
        *probe.rows.lock().unwrap() = parse_ps(ps).unwrap();
        inv.refresh("service");
        let page = rows_with(Some(&inv), Vec::new(), "", 100, "");
        let acts = |name: &str| page["items"].as_array().unwrap().iter().find(|r| r["name"] == name).unwrap_or_else(|| panic!("no {name}: {page}"))["actions"].clone();
        assert_eq!(acts("ducky-chat-a-run-3"), json!(["stop", "logs"]));
        assert_eq!(acts("plain"), json!(["stop", "restart", "logs"]));
    }

    #[test]
    fn an_image_run_says_what_it_does_without_secrets_and_when_it_ended() {
        let ps = r#"[
          {"Id":"r","Names":["ducky-chat-a-run-5"],"Image":"node:24","State":"exited","ExitCode":1,"ExitedAt":1700000900,
           "Command":["sh","-c","\n  NPM_TOKEN=abc123 npm test\nnpm run build"],"Labels":{"ducky.chat":"chat-a"}},
          {"Id":"u","Names":["ducky-chat-a-run-6"],"Image":"node:24","State":"running","ExitedAt":-62135596800,"Command":["sh","-c","sleep 9"],"Labels":{"ducky.chat":"chat-a"}},
          {"Id":"p","Names":["plain"],"Image":"redis","State":"exited","ExitCode":0,"ExitedAt":-62135596800,"Command":["sh","-c","redis --requirepass hunter2"],"Labels":{"ducky.chat":"chat-a"}}
        ]"#;
        let rows = parse_ps(ps).unwrap();
        let d = |id: &str| -> Value { serde_json::from_str(&rows.iter().find(|r| r.id == id).unwrap().detail).unwrap() };
        assert_eq!((&d("r")["runs"], &d("r")["ended"]), (&json!("NPM_TOKEN=[redacted] npm test"), &json!(1700000900)));
        assert_eq!((&d("u")["runs"], &d("u")["ended"]), (&json!("sleep 9"), &Value::Null), "it still runs");
        assert_eq!((&d("p")["runs"], &d("p")["ended"]), (&Value::Null, &Value::Null), "only a run's command is said; no time is no time");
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
    fn a_stack_container_belongs_to_the_chat_that_started_it() {
        let ps = |project: &str, chat: &str| {
            let labels = if chat.is_empty() { json!({"com.docker.compose.project": project, "com.docker.compose.service": "web"}) } else { json!({"com.docker.compose.project": project, "ducky.chat": chat}) };
            json!({"Id": format!("{project}-{chat}"), "Names": [format!("{project}-web-1")], "State": "running", "Labels": labels})
        };
        let text = json!([ps("ducky-acc2d4d4-shop", ""), ps("ducky-bbbbbbbb-shop", "chat-b"), ps("someone-elses", "")]).to_string();
        let owners = [("ducky-acc2d4d4-shop".to_string(), "acc2d4d4-l3-tab-test".to_string()), ("ducky-bbbbbbbb-shop".to_string(), "chat-x".to_string())];
        let rows = with_stack_owners(parse_ps(&text).unwrap(), &owners);
        // The ledger names the unlabelled one's chat; a label is never overwritten; an unknown project stays unowned.
        assert_eq!(rows.iter().map(|r| r.owner_chat.as_str()).collect::<Vec<_>>(), ["acc2d4d4-l3-tab-test", "chat-b", ""]);
    }

    #[test]
    fn a_stacks_services_are_listed() {
        let (inv, _) = loaded(EngineState::Ready);
        let shop = chat_rows(&inv).into_iter().find(|r| r["name"] == "shop").unwrap();
        assert_eq!(shop["running"], true);
        assert_eq!(shop["services"].as_array().unwrap().len(), 3);
        assert_eq!(shop["services"][0], json!({"name": "web", "container": "shop-web-1", "image": "node:22", "running": true, "paused": false, "exit_code": null, "tries": null, "volumes": [], "ports": [8080]}));
        assert_eq!(shop["services"][2]["running"], false);
        assert_eq!(shop["ports"], json!([8080]));
        assert_eq!(shop["open_ports"], shop["ports"]);
        assert_eq!(shop["networks"], json!(["shop_default"]));
        assert_eq!(shop["launched"], 1700000100.0);
        assert_eq!((&shop["owner_chat"], &shop["conv_id"]), (&json!("chat-a"), &json!("chat-a")));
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
        // S9.12: `app` and `sandbox` are kinds too, with or without an engine.
        assert_eq!(rows(&inv, "", 10, "app")["ok"], true);
        assert_eq!(rows_with(None, Vec::new(), "", 10, "service")["ok"], true, "no engine: an engine kind is empty, not bad");
    }

    #[test]
    fn native_sandboxes_and_their_apps_are_rows_with_memory_and_walls() {
        let native = || native_snapshots(vec![sandbox_row("chat-a", "native"), app_row("chat-a", "web", 4242, 61.5, "native")]);
        let all = rows_with(None, native(), "", 10, "");
        assert_eq!(all["ok"], true, "{all}");
        let ids: Vec<&str> = all["items"].as_array().unwrap().iter().map(|i| i["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["app:chat-a/web", "sandbox:chat-a"]);
        let apps = rows_with(None, native(), "", 10, "app");
        let app = &apps["items"][0];
        assert_eq!(apps["items"].as_array().unwrap().len(), 1);
        assert_eq!((&app["kind"], &app["state"], &app["owner_chat"]), (&json!("app"), &json!("running"), &json!("chat-a")));
        assert_eq!(app["conv_id"], "chat-a", "the view groups and opens rows by conv_id");
        assert_eq!((&app["memory_mb"], &app["walls"]), (&json!(61.5), &json!("native")));
        assert_eq!(app["actions"], json!([]), "no engine buttons on a native row");
        assert_eq!(rows_with(None, native(), "", 10, "sandbox")["items"][0]["walls"], "native");
        // Next to an engine's rows: both, the engine's word unchanged.
        let (inv, _probe, _) = setup(EngineState::Ready, 2);
        let both = rows_with(Some(&inv), native(), "", 10, "");
        assert!(both["items"].as_array().unwrap().iter().any(|i| i["kind"] == "app"), "{both}");
        assert_eq!(rows_with(None, native(), "", 10, "boats")["code"], "bad_kind");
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
