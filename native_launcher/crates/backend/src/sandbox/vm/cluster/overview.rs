//! What a cluster shows: kubectl's answers as the rows of the Kubernetes page.

use super::*;

/// Namespaces the cluster runs for itself: not the chat's workloads.
pub(super) const SYSTEM_NAMESPACES: [&str; 2] = ["kube-system", "local-path-storage"];
/// Recent events kept per pod and per deployment, newest first.
pub(super) const POD_EVENTS: usize = 5;
/// Recent events kept for the whole cluster, newest first.
pub(super) const CLUSTER_EVENTS: usize = 100;

/// The overview from `kubectl get pods`, `events`, `pvc` and `deployments,services,nodes`, each
/// `-A -o json`: `{ok, state: "running", workloads: [{name, namespace, kind, pods: [{name, state,
/// restarts, containers: [{name, state, reason, restarts}], events: [{type, reason, message,
/// count}]}]}], claims, services, nodes, events}`. A pod's workload is its owner (a Deployment's
/// ReplicaSet named without its hash), or the pod itself; its state is a waiting container's
/// reason (`CrashLoopBackOff`) before the phase. A Deployment also has `rollout: {desired, ready,
/// updated}` and its own `events`, and is listed without any pod too.
pub fn overview_from(pods: &str, events: &str, pvcs: &str, objects: &str) -> Value {
    let (events, objects) = (items(events), items(objects));
    let mut out = workloads_from(pods, &events, &objects);
    out["claims"] = Value::Array(claims_from(pvcs, false).unwrap_or_default());
    out["services"] = services_from(&objects);
    out["nodes"] = nodes_from(&objects);
    out["events"] = events_from(&events);
    out
}

/// The `items` of a `kubectl get -o json`; unreadable text has none.
pub(super) fn items(text: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(text).ok().and_then(|v| v["items"].as_array().cloned()).unwrap_or_default()
}

/// `{namespace, name, type, ports: [{name, port, target, protocol, node_port}]}` per service. The
/// API's own `default/kubernetes` is the cluster's, like the system namespaces.
pub(super) fn services_from(objects: &[Value]) -> Value {
    let rows = objects.iter().filter(|o| o["kind"] == "Service").filter_map(|service| {
        let (name, namespace) = (service["metadata"]["name"].as_str()?, service["metadata"]["namespace"].as_str().unwrap_or("default"));
        if SYSTEM_NAMESPACES.contains(&namespace) || (namespace, name) == ("default", "kubernetes") {
            return None;
        }
        let ports: Vec<Value> = service["spec"]["ports"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| json!({"name": p["name"], "port": p["port"], "target": p["targetPort"], "protocol": p["protocol"].as_str().unwrap_or("TCP"), "node_port": p["nodePort"]}))
            .collect();
        Some(json!({"namespace": namespace, "name": name, "type": service["spec"]["type"].as_str().unwrap_or("ClusterIP"), "ports": ports}))
    });
    Value::Array(rows.collect())
}

/// `{namespace: "", name, state: Ready|NotReady, reason, role, version}` per node: a node belongs
/// to no namespace. `reason` says why it isn't ready.
pub(super) fn nodes_from(objects: &[Value]) -> Value {
    let rows = objects.iter().filter(|o| o["kind"] == "Node").filter_map(|node| {
        let name = node["metadata"]["name"].as_str()?;
        let ready = node["status"]["conditions"].as_array().into_iter().flatten().find(|c| c["type"] == "Ready");
        let up = ready.is_some_and(|c| c["status"] == "True");
        let role = if node["metadata"]["labels"].get("node-role.kubernetes.io/control-plane").is_some() { "control-plane" } else { "worker" };
        let reason = ready.filter(|_| !up).map_or(Value::Null, |c| c["message"].clone());
        Some(json!({"namespace": "", "name": name, "state": if up { "Ready" } else { "NotReady" }, "reason": reason, "role": role, "version": node["status"]["nodeInfo"]["kubeletVersion"]}))
    });
    Value::Array(rows.collect())
}

/// The newest events of everything but the cluster's own namespaces:
/// `{namespace, about: "Pod/web-1", type, reason, message, count}`.
pub(super) fn events_from(events: &[Value]) -> Value {
    let rows = events.iter().rev().filter_map(|event| {
        let object = &event["involvedObject"];
        let namespace = object["namespace"].as_str().unwrap_or_default();
        if SYSTEM_NAMESPACES.contains(&namespace) {
            return None;
        }
        let about = format!("{}/{}", object["kind"].as_str().unwrap_or("?"), object["name"].as_str().unwrap_or("?"));
        let mut row = event_row(event);
        row["namespace"] = json!(namespace);
        row["about"] = json!(about);
        Some(row)
    });
    Value::Array(rows.take(CLUSTER_EVENTS).collect())
}

pub(super) fn event_row(event: &Value) -> Value {
    json!({"type": event["type"], "reason": event["reason"], "message": event["message"], "count": event["count"]})
}

/// A ReplicaSet's Deployment: its name without the hash.
pub(super) fn deployment_of(replica_set: &str) -> &str {
    replica_set.rsplit_once('-').map_or(replica_set, |(deployment, _)| deployment)
}

/// The claims in `kubectl get pvc -A -o json`: `{namespace, name, size}`, the size being the
/// requested storage (left out when unknown). `with_system` keeps the cluster's own namespaces.
/// Empty text is no claims; text that isn't that JSON is an error, never "none".
pub fn claims_from(text: &str, with_system: bool) -> Result<Vec<Value>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let list: Value = serde_json::from_str(text).map_err(|error| format!("unreadable claim list: {error}"))?;
    let items = list["items"].as_array().ok_or("the claim list has no items")?;
    Ok(items
        .iter()
        .filter_map(|claim| {
            let (name, namespace) = (claim["metadata"]["name"].as_str()?, claim["metadata"]["namespace"].as_str().unwrap_or("default"));
            if !with_system && SYSTEM_NAMESPACES.contains(&namespace) {
                return None;
            }
            let mut row = json!({"namespace": namespace, "name": name});
            if let Some(size) = claim["spec"]["resources"]["requests"]["storage"].as_str() {
                row["size"] = json!(size);
            }
            Some(row)
        })
        .collect())
}

/// `ns/name` of the first five claims, then "and N more".
pub(super) fn claim_names(claims: &[Value]) -> String {
    let mut names: Vec<String> = claims.iter().take(5).map(|c| format!("{}/{}", c["namespace"].as_str().unwrap_or(""), c["name"].as_str().unwrap_or(""))).collect();
    if claims.len() > 5 {
        names.push(format!("and {} more", claims.len() - 5));
    }
    names.join(", ")
}

pub(super) fn workloads_from(pods: &str, events: &[Value], objects: &[Value]) -> Value {
    let mut workloads: BTreeMap<(String, String, String), Vec<Value>> = BTreeMap::new();
    // By (namespace, name): what only the Deployment itself knows.
    let mut deployments: BTreeMap<(String, String), (Value, Vec<Value>)> = BTreeMap::new();
    for deployment in objects.iter().filter(|o| o["kind"] == "Deployment") {
        let (name, namespace) = (deployment["metadata"]["name"].as_str().unwrap_or_default(), deployment["metadata"]["namespace"].as_str().unwrap_or("default"));
        if name.is_empty() || SYSTEM_NAMESPACES.contains(&namespace) {
            continue;
        }
        // Kubernetes leaves a zero out of the status, and one replica is its default.
        let count = |key: &str| deployment["status"][key].as_u64().unwrap_or(0);
        let rollout = json!({"desired": deployment["spec"]["replicas"].as_u64().unwrap_or(1), "ready": count("readyReplicas"), "updated": count("updatedReplicas")});
        let about = |e: &&Value| {
            let (object, named) = (&e["involvedObject"], e["involvedObject"]["name"].as_str().unwrap_or_default());
            object["namespace"] == namespace && ((object["kind"] == "Deployment" && named == name) || (object["kind"] == "ReplicaSet" && deployment_of(named) == name))
        };
        let recent = events.iter().filter(about).rev().take(POD_EVENTS).map(event_row).collect();
        workloads.entry((namespace.to_string(), name.to_string(), "Deployment".to_string())).or_default();
        deployments.insert((namespace.to_string(), name.to_string()), (rollout, recent));
    }
    for pod in items(pods) {
        let (name, namespace) = (pod["metadata"]["name"].as_str().unwrap_or_default(), pod["metadata"]["namespace"].as_str().unwrap_or("default"));
        if name.is_empty() || SYSTEM_NAMESPACES.contains(&namespace) {
            continue;
        }
        let statuses = pod["status"]["containerStatuses"].as_array().cloned().unwrap_or_default();
        let containers: Vec<Value> = if statuses.is_empty() {
            // Not scheduled or pulled yet: the spec's containers, all waiting.
            pod["spec"]["containers"].as_array().into_iter().flatten().map(|c| json!({"name": c["name"], "state": "waiting", "reason": null, "restarts": 0})).collect()
        } else {
            statuses
                .iter()
                .map(|s| {
                    let state = ["running", "waiting", "terminated"].into_iter().find(|k| s["state"].get(*k).is_some()).unwrap_or("unknown");
                    json!({"name": s["name"], "state": state, "reason": s["state"][state]["reason"], "restarts": s["restartCount"].as_u64().unwrap_or(0)})
                })
                .collect()
        };
        let restarts: u64 = statuses.iter().filter_map(|s| s["restartCount"].as_u64()).sum();
        let waiting = statuses.iter().find_map(|s| s["state"]["waiting"]["reason"].as_str());
        let state = waiting.or_else(|| pod["status"]["phase"].as_str()).unwrap_or("Unknown");
        let about = |e: &&Value| e["involvedObject"]["kind"] == "Pod" && e["involvedObject"]["name"] == name && e["involvedObject"]["namespace"] == namespace;
        let recent: Vec<Value> = events.iter().filter(about).rev().take(POD_EVENTS).map(event_row).collect();
        let owner = &pod["metadata"]["ownerReferences"][0];
        let (kind, workload) = match (owner["kind"].as_str(), owner["name"].as_str()) {
            (Some("ReplicaSet"), Some(rs)) => ("Deployment", deployment_of(rs)),
            (Some(kind), Some(owner)) => (kind, owner),
            _ => ("Pod", name),
        };
        workloads
            .entry((namespace.to_string(), workload.to_string(), kind.to_string()))
            .or_default()
            .push(json!({"name": name, "state": state, "restarts": restarts, "containers": containers, "events": recent}));
    }
    let workloads: Vec<Value> = workloads
        .into_iter()
        .map(|((namespace, name, kind), pods)| {
            let mut row = json!({"name": name, "namespace": namespace, "kind": kind, "pods": pods});
            if let Some((rollout, recent)) = (kind == "Deployment").then(|| deployments.remove(&(namespace, name))).flatten() {
                row["rollout"] = rollout;
                row["events"] = Value::Array(recent);
            }
            row
        })
        .collect();
    json!({"ok": true, "state": "running", "workloads": workloads})
}
