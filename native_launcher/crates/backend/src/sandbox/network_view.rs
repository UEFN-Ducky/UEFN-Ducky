//! Why can't the frontend reach its API? (S7.24) A read of this chat's stacks as the network
//! sees them: each service's networks and DNS names, its private endpoints (`api:3000`, only
//! other services reach them) apart from its loopback URLs on the PC, and the shared networks
//! (S7.7) this chat joined with the service names of the other chats on them.
//!
//! Everything is built from the checked model (`stack_check::check_compose`) and what the
//! engine reports as bound ([`Binding`]); nothing here takes an address or a port from the
//! caller that the chat's own stack doesn't declare, and nothing names a host process.
//! Ports stay on 127.0.0.1: a conflict is answered with another port, never a wider address.

use std::collections::BTreeSet;

use serde_json::{json, Map, Value};

use super::vm::networks::{network_id, Seats, PREFIX};

pub const LOOPBACK: &str = "127.0.0.1";

/// One of this chat's stacks: its compose project and checked model.
pub struct Stack<'a> {
    pub chat: &'a str,
    pub project: &'a str,
    pub model: &'a Value,
}

/// A port the engine actually bound (`podman port`), read after apply and on each view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    pub project: String,
    pub service: String,
    pub target: u16,
    pub host_ip: String,
    pub host_port: u16,
}

fn services(model: &Value) -> impl Iterator<Item = (&String, &Value)> {
    model["services"].as_object().into_iter().flatten()
}

fn port_number(value: &Value) -> Option<u16> {
    match value {
        Value::Number(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
        // `expose: ["3000/tcp"]`; a range ("3000-3005") is not one endpoint and is skipped.
        Value::String(s) => s.split('/').next().and_then(|p| p.parse().ok()),
        _ => None,
    }
}

/// Ports other services reach this one on: each `ports[].target` and `expose` entry.
fn targets(service: &Value) -> Vec<u16> {
    let ports = service["ports"].as_array().into_iter().flatten().filter_map(|p| port_number(&p["target"]));
    let expose = service["expose"].as_array().into_iter().flatten().filter_map(port_number);
    let mut all: Vec<u16> = ports.chain(expose).collect();
    all.sort_unstable();
    all.dedup();
    all
}

/// `(physical network, DNS names, shared)` for each network the service is on.
fn service_networks(stack: &Stack, name: &str, service: &Value) -> Vec<(String, Vec<String>, bool)> {
    let keys: Vec<(String, Value)> = match service["networks"].as_object() {
        Some(nets) => nets.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => vec![("default".into(), Value::Null)],
    };
    keys.into_iter()
        .map(|(key, opts)| {
            let def = &stack.model["networks"][&key];
            let physical = def["name"].as_str().map(str::to_string).unwrap_or_else(|| format!("{}_{key}", stack.project));
            let shared = def["external"] == true && physical.starts_with(PREFIX);
            let mut names = vec![name.to_string()];
            names.extend(opts["aliases"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string));
            (physical, names, shared)
        })
        .collect()
}

fn bound<'b>(bindings: &'b [Binding], project: &str, service: &str) -> impl Iterator<Item = &'b Binding> {
    let (project, service) = (project.to_string(), service.to_string());
    bindings.iter().filter(move |b| b.project == project && b.service == service)
}

/// The view: `services` (this chat's only), `shared` (networks it joined, with the other
/// chats' service names), `engine` (`running` or `stopped`; stopped shows no host bindings).
pub fn members(chat: &str, stacks: &[Stack], bindings: Option<&[Binding]>, seats: &Seats) -> Value {
    let mut rows = Vec::new();
    for stack in stacks.iter().filter(|s| s.chat == chat) {
        for (name, service) in services(stack.model) {
            let networks: Vec<Value> = service_networks(stack, name, service)
                .into_iter()
                .map(|(network, names, shared)| json!({"network": network, "dns": names, "shared": shared}))
                .collect();
            let internal: Vec<String> = targets(service).iter().map(|t| format!("{name}:{t}")).collect();
            let (mut loopback, mut problems) = (Vec::new(), Vec::new());
            for b in bound(bindings.unwrap_or_default(), stack.project, name) {
                if b.host_ip == LOOPBACK {
                    loopback.push(format!("http://{LOOPBACK}:{}", b.host_port));
                } else {
                    problems.push(format!("{name}:{} is bound beyond this PC; Ducky only publishes on {LOOPBACK}: restart the stack.", b.target));
                }
            }
            rows.push(json!({
                "project": stack.project, "service": name, "networks": networks,
                "internal": internal, "loopback": if bindings.is_some() { json!(loopback) } else { Value::Null },
                "problems": problems,
            }));
        }
    }
    let shared: Vec<Value> = seats
        .iter()
        .filter(|(_, chats)| chats.contains_key(chat))
        .map(|(name, chats)| {
            let peers: Vec<Value> = chats
                .iter()
                .filter(|(c, _)| *c != chat)
                .map(|(_, seat)| json!({"chat": seat.title, "services": seat.members.iter().map(|m| &m.service).collect::<Vec<_>>()}))
                .collect();
            json!({"name": name, "network": network_id(name), "peers": peers})
        })
        .collect();
    json!({"engine": if bindings.is_some() { "running" } else { "stopped" }, "services": rows, "shared": shared})
}

/// A published port that is already taken, and the free one Ducky offers instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub service: String,
    pub target: u16,
    pub wanted: u16,
    pub offer: Option<u16>,
}

fn published(model: &Value) -> Vec<(String, u16, u16)> {
    services(model)
        .flat_map(|(name, s)| {
            s["ports"].as_array().into_iter().flatten().filter_map(move |p| Some((name.clone(), port_number(&p["target"])?, port_number(&p["published"])?)))
        })
        .collect()
}

/// Before apply: each published port already in `taken` (this PC's listening ports) or asked
/// for twice in the model, with the next free port above it.
pub fn port_conflicts(model: &Value, taken: &BTreeSet<u16>) -> Vec<Conflict> {
    let asked = published(model);
    let mut avoid: BTreeSet<u16> = taken.iter().copied().chain(asked.iter().map(|a| a.2)).collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (service, target, wanted) in asked {
        if !taken.contains(&wanted) && seen.insert(wanted) {
            continue;
        }
        let offer = (wanted.saturating_add(1)..=u16::MAX).find(|p| !avoid.contains(p));
        avoid.extend(offer);
        out.push(Conflict { service, target, wanted, offer });
    }
    out
}

/// The checked model with `c.offer` as the published port, only once the person said yes.
pub fn apply_offer(model: &Value, c: &Conflict, confirmed: bool) -> Result<Value, String> {
    let Some(offer) = c.offer else {
        return Err(format!("Port {} is taken and no free port is left above it: stop what uses it.", c.wanted));
    };
    if !confirmed {
        return Err(format!("Port {} is taken on this PC. Use {offer} for {}:{} instead? Confirm to change the stack.", c.wanted, c.service, c.target));
    }
    let mut out = model.clone();
    let port = out["services"][&c.service]["ports"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .find(|p| port_number(&p["target"]) == Some(c.target) && port_number(&p["published"]) == Some(c.wanted))
        .ok_or_else(|| format!("{} no longer publishes {}.", c.service, c.wanted))?;
    port["published"] = json!(offer.to_string());
    port["host_ip"] = json!(LOOPBACK);
    Ok(out)
}

/// After apply (and on each view): each published port as the engine really bound it. A port
/// taken between the check and the start (a lost race) or a forward that changed shows up here.
pub fn recheck(stack: &Stack, bindings: Option<&[Binding]>) -> Result<Vec<Value>, String> {
    let bindings = bindings.ok_or("The engine is stopped: start the stack to see its ports.")?;
    let mut out = Vec::new();
    for (service, target, wanted) in published(stack.model) {
        let got = bound(bindings, stack.project, &service).find(|b| b.target == target);
        let problem = match got {
            None => Some(format!("{service}:{target} is not bound on {wanted}: something else took the port; pick another.")),
            Some(b) if b.host_ip != LOOPBACK => Some(format!("{service}:{target} is bound beyond this PC: restart the stack.")),
            Some(b) if b.host_port != wanted => Some(format!("{service}:{target} asked for {wanted} but listens on {}.", b.host_port)),
            Some(_) => None,
        };
        out.push(json!({"service": service, "target": target, "wanted": wanted, "host_port": got.map(|b| b.host_port), "problem": problem}));
    }
    Ok(out)
}

/// What `explain` asks the engine; every argument comes from the chat's own declared model.
pub trait Probe {
    /// Does `name` resolve on `network` (from a helper on that network)?
    fn resolves(&self, network: &str, name: &str) -> bool;
    /// Does `name:port` accept a connection on `network`?
    fn answers(&self, network: &str, name: &str, port: u16) -> bool;
    /// Does `127.0.0.1:port` accept a connection on the PC?
    fn loopback_answers(&self, port: u16) -> bool;
}

/// A narrow check of one declared endpoint of this chat's own stack: name resolution, the
/// binding and readiness as separate facts.
pub fn explain(chat: &str, stacks: &[Stack], bindings: Option<&[Binding]>, probe: &dyn Probe, project: &str, service: &str, port: u16) -> Result<Value, String> {
    let stack = stacks.iter().find(|s| s.chat == chat && s.project == project).ok_or_else(|| format!("No stack {project} in this sandbox."))?;
    let svc = stack.model["services"].get(service).ok_or_else(|| format!("The stack {project} has no service {service}."))?;
    let declared = targets(svc);
    if !declared.contains(&port) {
        return Err(format!("{service} declares no port {port}; it declares {declared:?}."));
    }
    let bindings = bindings.ok_or("The engine is stopped: start the stack, then check again.")?;
    let mut resolves = Map::new();
    let mut answers = Map::new();
    for (network, _, _) in service_networks(stack, service, svc) {
        let found = probe.resolves(&network, service);
        answers.insert(network.clone(), json!(found && probe.answers(&network, service, port)));
        resolves.insert(network, json!(found));
    }
    let host = bound(bindings, project, service).find(|b| b.target == port && b.host_ip == LOOPBACK).map(|b| b.host_port);
    Ok(json!({
        "endpoint": format!("{service}:{port}"),
        "resolves": resolves,
        "answers": answers,
        "loopback": host.map(|p| format!("http://{LOOPBACK}:{p}")),
        "loopback_answers": host.map(|p| probe.loopback_answers(p)),
    }))
}

#[cfg(test)]
mod tests {
    use super::super::vm::networks::{Member, Seat};
    use super::*;
    use std::collections::BTreeMap;

    fn shop() -> Value {
        json!({
            "name": "shop",
            "services": {
                "web": {"image": "nginx", "ports": [{"target": 80, "published": "8080", "host_ip": LOOPBACK}],
                        "networks": {"default": null, "shared": {"aliases": ["frontend"]}}},
                "api": {"image": "node", "expose": ["3000/tcp"], "networks": {"default": {"aliases": ["backend"]}}},
            },
            "networks": {"default": {"name": "shop_default"}, "shared": {"external": true, "name": "ducky-net-team-dev"}},
        })
    }

    fn b(project: &str, service: &str, target: u16, port: u16) -> Binding {
        Binding { project: project.into(), service: service.into(), target, host_ip: LOOPBACK.into(), host_port: port }
    }

    fn seats(with_peer: bool) -> Seats {
        let mut chats = BTreeMap::from([("a".to_string(), Seat { title: "Shop".into(), members: vec![Member { container: "shop-web-1".into(), service: "web".into() }] })]);
        if with_peer {
            chats.insert("b".into(), Seat { title: "Payments".into(), members: vec![Member { container: "pay-api-1".into(), service: "pay".into() }] });
        }
        BTreeMap::from([("team-dev".to_string(), chats)])
    }

    struct Fake {
        down: &'static str,
    }

    impl Probe for Fake {
        fn resolves(&self, _network: &str, _name: &str) -> bool {
            true
        }
        fn answers(&self, _network: &str, name: &str, _port: u16) -> bool {
            name != self.down
        }
        fn loopback_answers(&self, _port: u16) -> bool {
            self.down.is_empty()
        }
    }

    #[test]
    fn aliases_internal_endpoints_and_loopback_urls_are_separate() {
        let model = shop();
        let stacks = [Stack { chat: "a", project: "shop", model: &model }];
        let view = members("a", &stacks, Some(&[b("shop", "web", 80, 8080)]), &BTreeMap::new());
        let rows = view["services"].as_array().unwrap();
        let api = rows.iter().find(|r| r["service"] == "api").unwrap();
        assert_eq!(api["networks"], json!([{"network": "shop_default", "dns": ["api", "backend"], "shared": false}]));
        assert_eq!(api["internal"], json!(["api:3000"]));
        assert_eq!(api["loopback"], json!([]), "api has no URL on the PC");
        let web = rows.iter().find(|r| r["service"] == "web").unwrap();
        assert_eq!(web["loopback"], json!(["http://127.0.0.1:8080"]));
        assert_eq!(web["networks"][1], json!({"network": "ducky-net-team-dev", "dns": ["web", "frontend"], "shared": true}));
    }

    #[test]
    fn duplicate_names_in_two_independent_projects_stay_apart() {
        let mut model = shop();
        model["networks"]["default"] = json!({});
        let stacks = [Stack { chat: "a", project: "shop", model: &model }, Stack { chat: "a", project: "shop2", model: &model }];
        let view = members("a", &stacks, Some(&[b("shop2", "web", 80, 8081)]), &BTreeMap::new());
        let rows = view["services"].as_array().unwrap();
        let apis: Vec<&Value> = rows.iter().filter(|r| r["service"] == "api").collect();
        assert_eq!(apis.len(), 2);
        assert_eq!(apis[0]["networks"][0]["network"], "shop_default");
        assert_eq!(apis[1]["networks"][0]["network"], "shop2_default", "each project has its own network");
        let webs: Vec<&Value> = rows.iter().filter(|r| r["service"] == "web").collect();
        assert_eq!(webs[0]["loopback"], json!([]), "shop2's binding is not shop's");
        assert_eq!(webs[1]["loopback"], json!(["http://127.0.0.1:8081"]));
    }

    #[test]
    fn join_and_leave_show_and_hide_the_other_chats_service_names() {
        let model = shop();
        let stacks = [Stack { chat: "a", project: "shop", model: &model }];
        let joined = members("a", &stacks, Some(&[]), &seats(true));
        assert_eq!(joined["shared"], json!([{"name": "team-dev", "network": "ducky-net-team-dev", "peers": [{"chat": "Payments", "services": ["pay"]}]}]));
        assert_eq!(members("a", &stacks, Some(&[]), &seats(false))["shared"][0]["peers"], json!([]), "the peer left");
        assert_eq!(members("c", &stacks, Some(&[]), &seats(true))["shared"], json!([]), "an outsider sees no shared network");
    }

    #[test]
    fn unowned_stacks_are_never_shown_or_checked() {
        let model = shop();
        let stacks = [Stack { chat: "b", project: "shop", model: &model }];
        assert_eq!(members("a", &stacks, Some(&[]), &BTreeMap::new())["services"], json!([]));
        let err = explain("a", &stacks, Some(&[]), &Fake { down: "" }, "shop", "api", 3000).unwrap_err();
        assert_eq!(err, "No stack shop in this sandbox.");
        let mine = [Stack { chat: "a", project: "shop", model: &model }];
        assert!(explain("a", &mine, Some(&[]), &Fake { down: "" }, "shop", "api", 22).unwrap_err().contains("declares no port 22"));
    }

    #[test]
    fn a_taken_port_gets_an_offer_applied_only_on_confirm() {
        let mut model = shop();
        model["services"]["api"]["ports"] = json!([{"target": 3000, "published": "8080", "host_ip": LOOPBACK}]);
        let taken = BTreeSet::from([8081]);
        let conflicts = port_conflicts(&model, &taken);
        assert_eq!(conflicts, [Conflict { service: "api".into(), target: 3000, wanted: 8080, offer: Some(8082) }], "8080 twice; 8081 is taken");
        assert!(apply_offer(&model, &conflicts[0], false).unwrap_err().contains("Use 8082 for api:3000 instead?"));
        let fixed = apply_offer(&model, &conflicts[0], true).unwrap();
        assert_eq!(fixed["services"]["api"]["ports"][0], json!({"target": 3000, "published": "8082", "host_ip": LOOPBACK}));
        assert_eq!(fixed["services"]["web"]["ports"][0]["published"], "8080", "the first asker keeps its port");
        assert!(port_conflicts(&fixed, &taken).is_empty());
        assert!(port_conflicts(&shop(), &BTreeSet::new()).is_empty());
    }

    #[test]
    fn a_lost_port_race_and_a_changed_forward_are_reported() {
        let model = shop();
        let stack = Stack { chat: "a", project: "shop", model: &model };
        let ok = recheck(&stack, Some(&[b("shop", "web", 80, 8080)])).unwrap();
        assert_eq!(ok[0]["problem"], Value::Null);
        let lost = recheck(&stack, Some(&[])).unwrap();
        assert!(lost[0]["problem"].as_str().unwrap().contains("something else took the port"));
        let moved = recheck(&stack, Some(&[b("shop", "web", 80, 9090)])).unwrap();
        assert_eq!(moved[0]["problem"], "web:80 asked for 8080 but listens on 9090.");
        let mut wide = b("shop", "web", 80, 8080);
        wide.host_ip = "0.0.0.0".into();
        assert!(recheck(&stack, Some(&[wide.clone()])).unwrap()[0]["problem"].as_str().unwrap().contains("beyond this PC"));
        let view = members("a", &[stack], Some(&[wide]), &BTreeMap::new());
        let web = view["services"].as_array().unwrap().iter().find(|r| r["service"] == "web").unwrap().clone();
        assert_eq!(web["loopback"], json!([]), "a wide binding is never shown as a URL");
        assert_eq!(web["problems"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_stopped_engine_shows_no_bindings_and_checks_nothing() {
        let model = shop();
        let stacks = [Stack { chat: "a", project: "shop", model: &model }];
        let view = members("a", &stacks, None, &BTreeMap::new());
        assert_eq!(view["engine"], "stopped");
        assert!(view["services"].as_array().unwrap().iter().all(|r| r["loopback"].is_null()));
        assert!(recheck(&stacks[0], None).unwrap_err().contains("stopped"));
        assert!(explain("a", &stacks, None, &Fake { down: "" }, "shop", "web", 80).unwrap_err().contains("stopped"));
    }

    #[test]
    fn an_unreachable_declared_service_reports_each_fact_apart() {
        let model = shop();
        let stacks = [Stack { chat: "a", project: "shop", model: &model }];
        let binds = [b("shop", "web", 80, 8080)];
        let api = explain("a", &stacks, Some(&binds), &Fake { down: "api" }, "shop", "api", 3000).unwrap();
        assert_eq!(api["resolves"], json!({"shop_default": true}));
        assert_eq!(api["answers"], json!({"shop_default": false}), "the name resolves but nothing listens");
        assert_eq!(api["loopback"], Value::Null);
        let web = explain("a", &stacks, Some(&binds), &Fake { down: "" }, "shop", "web", 80).unwrap();
        assert_eq!(web["loopback"], "http://127.0.0.1:8080");
        assert_eq!(web["loopback_answers"], true);
        assert_eq!(web["answers"], json!({"shop_default": true, "ducky-net-team-dev": true}));
    }
}
