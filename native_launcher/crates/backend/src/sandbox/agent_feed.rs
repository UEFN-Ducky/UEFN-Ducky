//! The shared inventory as the agents' reads see it ([`InventoryFeed`]): the services, images
//! and clusters the engine lists, and what they make together: stacks (and Kubernetes-file
//! pods), networks and the chat's volumes. Cache and Ducky's own records only, never a probe.
//!
//! [`container`] finds one of a chat's containers by what an agent calls it: the row's name or
//! id, `stack/service`, or the service's own name when only one container answers to it.
//! [`last_lines`] is the one engine call here (`podman logs --tail`), for a VM that is up.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::agent_reads::{now_ms, Event, Feed, Job, Resource, LOG_LINES};
use crate::sandbox::inventory::{Inventory, Row};
use crate::sandbox::vm::{self, stacks};
use crate::sandbox::volumes::{State, Volume};
use crate::sandbox::{containers, rows};

/// The shared inventory (S6.19b) as the reads' feed: its cached rows only, never a probe.
pub struct InventoryFeed(pub Arc<Inventory>);

impl Feed for InventoryFeed {
    fn resources(&self) -> Vec<Resource> {
        let mut out: Vec<Resource> = self
            .0
            .snapshots()
            .into_iter()
            .flat_map(|snap| {
                let seen = snap.last_seen_ms.unwrap_or(0);
                snap.rows.into_iter().filter(|r| !rows::ducky_own(r)).map(move |r| listed(r, seen))
            })
            .collect();
        out.extend(groups(&self.0));
        // A unit test never reads this install's volume index.
        if !cfg!(test) {
            if let Ok(volumes) = containers::live_volumes() {
                out.extend(volumes.chats().iter().flat_map(|chat| volumes.list(chat)).map(volume));
            }
        }
        out
    }
    fn jobs(&self) -> Vec<Job> {
        Vec::new()
    }
    fn events(&self) -> Vec<Event> {
        crate::sandbox::events::store().agent_events()
    }
}

fn parsed(row: &Row) -> Value {
    serde_json::from_str(&row.detail).unwrap_or_default()
}

fn numbers(list: &Value) -> Vec<u16> {
    list.as_array().into_iter().flatten().filter_map(|p| p.as_u64().and_then(|n| u16::try_from(n).ok())).collect()
}

/// One engine row: its health check as podman's status read it (`rows`: healthy, unhealthy,
/// starting; none without a check), its ports on this PC and its detail in words.
fn listed(row: Row, seen: u64) -> Resource {
    let detail = parsed(&row);
    Resource {
        health: detail["health"].as_str().unwrap_or_default().to_string(),
        ports: numbers(&detail["ports"]),
        size_bytes: detail["size_mb"].as_f64().map_or(0, |mb| (mb * 1024.0 * 1024.0) as u64),
        detail: if detail.is_object() { said(&row.owner_chat, &detail) } else { row.detail },
        id: row.id,
        kind: row.kind,
        name: row.name,
        owner_chat: row.owner_chat,
        state: row.state,
        updated_ms: seen,
        ..Default::default()
    }
}

/// A row's vetted detail as one line: the JSON it is kept as was cut in the middle.
fn said(chat: &str, detail: &Value) -> String {
    let s = |key: &str| detail[key].as_str().unwrap_or_default();
    let mut parts = Vec::new();
    if !s("image").is_empty() {
        parts.push(format!("image {}", s("image")));
    }
    if !s("project").is_empty() {
        parts.push(format!("service {} of the stack {}", s("service"), plain(chat, s("project"))));
    } else if !s("pod").is_empty() {
        parts.push(format!("in the pod {}", plain(chat, s("pod"))));
    } else if !s("cluster").is_empty() {
        parts.push(format!("in the cluster {}", s("cluster")));
    }
    let networks: Vec<&str> = detail["networks"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !networks.is_empty() {
        parts.push(format!("network {}", networks.join(", ")));
    }
    if let Some(restarts) = detail["restarts"].as_u64().filter(|n| *n > 0) {
        parts.push(match detail["tries"].as_u64().filter(|of| *of > 0) {
            Some(of) => format!("restarted {restarts} of {of} times"),
            None => format!("restarted {restarts} times"),
        });
    }
    parts.join("; ")
}

/// A stack, pod or container as its chat named it: Ducky puts the chat in front (a hash of it
/// for a compose project, its first characters for a pod, all of it for a lone container).
pub fn plain<'a>(chat: &str, name: &'a str) -> &'a str {
    let owner = vm::OwnerKey::new(chat, "");
    [stacks::project_name(chat, ""), containers::service_container(&owner, ""), format!("ducky-{}-", vm::build::short(&owner))]
        .iter()
        .find_map(|front| name.strip_prefix(front.as_str()).filter(|rest| !rest.is_empty()))
        .unwrap_or(name)
}

/// The stacks and Kubernetes-file pods (kind `stack`) and the networks the chats' containers
/// make together.
fn groups(inv: &Inventory) -> Vec<Resource> {
    let mut out: Vec<Resource> = Vec::new();
    for row in rows::chat_rows(inv) {
        let s = |key: &str| row[key].as_str().unwrap_or_default().to_string();
        let (chat, seen) = (s("owner_chat"), row["last_seen_ms"].as_u64().unwrap_or(0));
        if matches!(row["kind"].as_str(), Some("stack" | "kube")) {
            let services: Vec<String> = row["services"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|svc| {
                    let state = match svc["running"].as_bool() {
                        Some(true) => "running",
                        Some(false) => "stopped",
                        None => "not known now",
                    };
                    format!("{} ({state})", svc["name"].as_str().unwrap_or_default())
                })
                .collect();
            let what = if row["kind"] == "kube" { "Kubernetes pod with" } else { "services" };
            out.push(Resource {
                id: s("id"),
                kind: "stack".into(),
                name: plain(&chat, row["name"].as_str().unwrap_or_default()).to_string(),
                owner_chat: chat.clone(),
                state: s("state"),
                detail: format!("{what} {}", services.join(", ")),
                ports: numbers(&row["ports"]),
                updated_ms: seen,
                ..Default::default()
            });
        }
        for network in row["networks"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let id = format!("network:{chat}/{network}");
            if !out.iter().any(|r| r.id == id) {
                out.push(Resource { id, kind: "network".into(), name: network.into(), owner_chat: chat.clone(), state: "present".into(), updated_ms: seen, ..Default::default() });
            }
        }
    }
    out
}

/// One of a chat's volumes, from Ducky's own index.
fn volume(v: Volume) -> Resource {
    let used = v.mounts.len();
    Resource {
        id: v.engine,
        kind: "volume".into(),
        name: v.key.name,
        owner_chat: v.key.chat,
        state: if v.state == State::Retained { "kept" } else { "attached" }.into(),
        detail: format!("of {}; mounted by {used} container{}", v.key.project, if used == 1 { "" } else { "s" }),
        size_bytes: v.size.unwrap_or(0),
        updated_ms: now_ms(),
        ..Default::default()
    }
}

/// `chat`'s container an agent calls `asked`, or None (none, or more than one answers to it).
pub fn container(inv: &Inventory, chat: &str, asked: &str) -> Option<Row> {
    let asked = asked.trim();
    if chat.is_empty() || asked.is_empty() {
        return None;
    }
    let mine: Vec<Row> = inv.snapshot("service")?.rows.into_iter().filter(|r| r.owner_chat == chat && !rows::ducky_own(r)).collect();
    if let Some(row) = mine.iter().find(|r| r.name == asked || r.id == asked) {
        return Some(row.clone());
    }
    let mut named = mine.into_iter().filter(|r| {
        let detail = parsed(r);
        let s = |key: &str| detail[key].as_str().unwrap_or_default().to_string();
        let (project, service, pod) = (s("project"), s("service"), s("pod"));
        if !project.is_empty() {
            return !service.is_empty() && (asked == service || asked == format!("{}/{service}", plain(chat, &project)) || asked == format!("{project}/{service}"));
        }
        if !pod.is_empty() {
            let (own, name) = (plain(chat, &pod), r.name.strip_prefix(&format!("{pod}-")).unwrap_or(&r.name));
            return asked == pod || asked == own || asked == name || asked == format!("{own}/{name}");
        }
        s("given") == asked || plain(chat, &r.name) == asked
    });
    let row = named.next()?;
    // Every container of a pod starts and stops with it, so any of them stands for the pod.
    let same_pod = |other: &Row| parsed(&row)["pod"].as_str().is_some_and(|pod| !pod.is_empty() && parsed(other)["pod"] == pod);
    named.all(|other| same_pod(&other)).then_some(row)
}

/// The container's last [`LOG_LINES`] log lines; none when the VM isn't up (nothing is woken)
/// or Podman refuses. Blocking.
pub fn last_lines(engine: &dyn vm::Engine, chat: &str, container: &str) -> Vec<String> {
    if engine.state() != vm::EngineState::Ready {
        return Vec::new();
    }
    let job = vm::JobSpec {
        program: "podman".into(),
        args: ["logs", "--tail", &LOG_LINES.to_string(), container].map(str::to_string).to_vec(),
        cwd: None,
        env: Vec::new(),
        timeout: Duration::from_secs(10),
    };
    let op = vm::OperationKey(format!("agent-log-{}", crate::api::uuid4()));
    match engine.run(&op, &vm::OwnerKey::new(chat, chat), &job) {
        Ok(ran) if ran.exit_code == 0 => {
            [ran.stdout, ran.stderr].iter().flat_map(|out| String::from_utf8_lossy(out).lines().map(str::to_string).collect::<Vec<_>>()).filter(|line| !line.trim().is_empty()).collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::sandbox::inventory::{tests::FakeProbe, KINDS};
    use crate::sandbox::tools::agent_reads::{inspect_service, inventory, Caller};

    const CHAT: &str = "chat-a";

    fn project(name: &str) -> String {
        stacks::project_name(CHAT, name)
    }

    fn row(name: &str, chat: &str, detail: Value) -> Row {
        Row { id: format!("id-{name}"), kind: "service".into(), name: name.into(), owner_chat: chat.into(), state: "running".into(), detail: detail.to_string() }
    }

    /// The chat's stack `shop` (web, db), a pod `probe` with two containers, a lone container,
    /// and another chat's stack.
    fn shop() -> Arc<Inventory> {
        let (web, db) = (format!("{}-web-1", project("shop")), format!("{}-db-1", project("shop")));
        let lone = containers::service_container(&vm::OwnerKey::new(CHAT, ""), "cache");
        let rows = vec![
            row(&web, CHAT, json!({"image": "nginx:1", "project": project("shop"), "service": "web", "ports": [18080], "networks": ["shop-net"], "health": "healthy", "restarts": 2})),
            row(&db, CHAT, json!({"image": "postgres:17", "project": project("shop"), "service": "db", "networks": ["shop-net"]})),
            row("ducky-chat-a-probe-one", CHAT, json!({"image": "alpine", "pod": "ducky-chat-a-probe", "ports": [18081]})),
            row("ducky-chat-a-probe-two", CHAT, json!({"image": "alpine", "pod": "ducky-chat-a-probe", "ports": [18081]})),
            row(&lone, CHAT, json!({"image": "redis:7"})),
            row("ducky-chat-a-queue-2", CHAT, json!({"image": "nats:2", "given": "queue"})),
            row("theirs", "chat-b", json!({"image": "x", "project": "ducky-other-shop", "service": "web", "ports": [19000], "networks": ["their-net"]})),
        ];
        let inv = Inventory::new(FakeProbe::listing(rows), KINDS, crate::sandbox::inventory::system_clock());
        inv.refresh("service");
        inv
    }

    fn me() -> Caller {
        Caller { chat: CHAT.into(), project: String::new() }
    }

    fn names(out: &Value) -> Vec<String> {
        out["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn stacks_pods_and_networks_are_rows_of_their_own_kind() {
        let feed = InventoryFeed(shop());
        let mut stacks = names(&inventory(&feed, &me(), "stack", ""));
        stacks.sort();
        assert_eq!(stacks, ["probe", "shop"], "a stack by the name the chat gave it, and its pod");
        assert_eq!(names(&inventory(&feed, &me(), "network", "")), ["shop-net"], "once, and never another chat's");
        let all = inventory(&feed, &me(), "all", "").to_string();
        assert!(!all.contains("theirs") && !all.contains("their-net"), "{all}");
        assert_eq!(inventory(&feed, &me(), "service", "")["items"].as_array().unwrap().len(), 6);
    }

    #[test]
    fn a_service_reads_with_its_ports_and_its_detail_in_words() {
        let out = inspect_service(&InventoryFeed(shop()), &me(), &format!("{}-web-1", project("shop")));
        assert_eq!(out["ports"], json!([18080]), "{out}");
        assert_eq!(out["health"], "healthy");
        assert_eq!(out["detail"], "image nginx:1; service web of the stack shop; network shop-net; restarted 2 times");
    }

    #[test]
    fn a_container_answers_to_what_an_agent_calls_it() {
        let inv = shop();
        let found = |asked: &str| container(&inv, CHAT, asked).map(|r| r.name);
        let web = format!("{}-web-1", project("shop"));
        for asked in [web.as_str(), "web", "shop/web", &format!("id-{web}")] {
            assert_eq!(found(asked).as_deref(), Some(web.as_str()), "{asked}");
        }
        assert_eq!(found("cache"), Some(containers::service_container(&vm::OwnerKey::new(CHAT, ""), "cache")));
        assert_eq!(found("probe").as_deref(), Some("ducky-chat-a-probe-one"), "a pod is one thing to start and stop");
        assert_eq!(found("probe/two").as_deref(), Some("ducky-chat-a-probe-two"));
        assert_eq!(found("queue").as_deref(), Some("ducky-chat-a-queue-2"), "by the name it was given");
        assert_eq!(found("theirs"), None, "another chat's");
        assert_eq!(found(""), None);
        assert_eq!(container(&inv, "", "web"), None);
    }

    #[test]
    fn a_chat_reaches_the_ports_its_own_running_containers_publish() {
        let inv = shop();
        assert_eq!(rows::published_ports(&inv, CHAT), [18080, 18081], "each once, the pod's two containers share one");
        assert_eq!(rows::published_ports(&inv, "chat-b"), [19000]);
        assert_eq!(rows::published_ports(&inv, ""), [18080, 18081, 19000], "every chat's, as the tab asks");
        assert!(rows::published_ports(&inv, "chat-c").is_empty());
        // Stopped, or a listing the engine can't vouch for now: no port is claimed.
        inv.restart();
        assert!(rows::published_ports(&inv, CHAT).is_empty());
    }

    #[test]
    fn a_name_two_stacks_share_is_not_guessed() {
        let rows = vec![
            row("one", CHAT, json!({"project": project("shop"), "service": "web"})),
            row("two", CHAT, json!({"project": project("blog"), "service": "web"})),
        ];
        let inv = Inventory::new(FakeProbe::listing(rows), KINDS, crate::sandbox::inventory::system_clock());
        inv.refresh("service");
        assert_eq!(container(&inv, CHAT, "web"), None);
        assert_eq!(container(&inv, CHAT, "blog/web").map(|r| r.name).as_deref(), Some("two"));
    }
}
