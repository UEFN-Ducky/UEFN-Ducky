//! The offline device-graph simulator (`backend/testing/device_sim.py` with its catalog
//! `device_semantics.py`): no UEFN needed once a snapshot exists. Event propagation along
//! wired edges, the graph audit, and the Verse-source device scan.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::files::paths::pyrepr;
use crate::store::pyjson::{pystr, truthy};

/// `DEVICE_SEMANTICS`, in Python's order (lookups walk it first to last).
pub static DEVICE_SEMANTICS: LazyLock<Value> = LazyLock::new(|| {
    let entry = |aliases: &[&str], emits: &[&str], receives: &[&str], effects: &[(&str, &str)]| {
        json!({"aliases": aliases, "emits": emits, "receives": receives,
               "effects": effects.iter().map(|(kind, detail)| json!({"kind": kind, "detail": detail})).collect::<Vec<_>>()})
    };
    json!({
        "button_device": entry(&["Button_Device", "BP_Creative_Button", "CreativeButton"], &["InteractedWithEvent", "PressedEvent"], &["Enable", "Disable"], &[]),
        "trigger_device": entry(&["Trigger_Device", "BP_Creative_Trigger", "CreativeTrigger"], &["TriggeredEvent"], &["Trigger", "Enable", "Disable"], &[("signal", "fires TriggeredEvent to wired listeners")]),
        "item_granter_device": entry(&["Item_Granter_Device", "BP_Creative_ItemGranter", "ItemGranter"], &["ItemGrantedEvent"], &["GrantItem", "GrantItemToAll"], &[("grant_item", "grants configured item to instigator")]),
        "conditional_button_device": entry(&["Conditional_Button_Device"], &["ActivatedEvent", "NotActivatedEvent"], &["Activate", "Enable", "Disable"], &[]),
        "teleporter_device": entry(&["Teleporter_Device", "BP_Creative_Teleporter"], &["TeleportedEvent"], &["Teleport", "Enable", "Disable"], &[("teleport", "moves player to teleporter / linked target")]),
        "player_spawner_device": entry(&["Player_Spawner_Device", "BP_PlayerSpawner", "PlayerSpawnPad"], &["SpawnedEvent"], &["Enable", "Disable", "Spawn"], &[("spawn", "spawns a player at this pad")]),
        "score_manager_device": entry(&["Score_Manager_Device", "ScoreManager"], &["ScoreUpdatedEvent", "ScoreReachedEvent"], &["Activate", "AddScore", "SetScore"], &[("score", "changes player/team score")]),
        "hud_message_device": entry(&["HUD_Message_Device", "HUDMessage"], &[], &["Show", "Hide"], &[("hud", "shows HUD message to player")]),
        "timer_device": entry(&["Timer_Device", "BP_Creative_Timer"], &["SuccessEvent", "FailureEvent"], &["Start", "Stop", "Reset"], &[("timer", "starts/stops a countdown")]),
        "movement_modulator_device": entry(&["Movement_Modulator_Device", "MovementModulator"], &[], &["Enable", "Disable", "Activate"], &[("movement", "modifies player movement (speed/jump/etc.)")]),
        "volume_device": entry(&["volume_device", "Volume_Device"], &["AgentEntersEvent", "AgentExitsEvent"], &["Enable", "Disable"], &[]),
        "cinematic_sequence_device": entry(&["Cinematic_Sequence_Device", "CinematicSequence"], &["StoppedEvent", "EndedEvent"], &["Play", "Stop", "Pause"], &[("cinematic", "plays assigned Level Sequence")]),
        "verse_script": entry(&["VerseDevice_C"], &["*"], &["*"], &[("verse", "custom Verse logic — inspect source for exact behavior")]),
    })
});

/// `str(value or "")`.
fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// `list(entry.get(key) or [])` as strings.
fn strings(entry: &Value, key: &str) -> Vec<String> {
    entry[key].as_array().map(|a| a.iter().map(pystr).collect()).unwrap_or_default()
}

/// `_normalize_class`: `_C`, then `_Device`, cut off the end.
fn normalize_class(cls: &str) -> String {
    let mut text = cls.trim();
    for suffix in ["_C", "_Device"] {
        text = text.strip_suffix(suffix).unwrap_or(text);
    }
    text.to_string()
}

/// `resolve_semantics`: (catalog key, entry) for a device class, or verse_script / unknown.
pub fn resolve_semantics(cls: &str, kind: &str) -> (String, Value) {
    let catalog = DEVICE_SEMANTICS.as_object().expect("the catalog is an object");
    let low = cls.to_lowercase();
    let norm = normalize_class(cls).to_lowercase();
    for (key, entry) in catalog {
        if key.to_lowercase() == low || key.to_lowercase() == norm {
            return (key.clone(), entry.clone());
        }
        for alias in strings(entry, "aliases") {
            let a = alias.to_lowercase();
            if a == low || low.contains(&a) || a.contains(&low) || a == norm {
                return (key.clone(), entry.clone());
            }
        }
    }
    if kind == "verse_script" || kind == "verse_source" || low.contains("versedevice") {
        return ("verse_script".into(), catalog["verse_script"].clone());
    }
    ("unknown".into(), json!({"emits": [], "receives": [], "effects": [], "aliases": []}))
}

fn list<'a>(snapshot: &'a Value, key: &str) -> &'a [Value] {
    snapshot[key].as_array().map(Vec::as_slice).unwrap_or_default()
}

/// `_node_index`: each node under its id, path and label, as written and lower-case.
fn node_index(snapshot: &Value) -> HashMap<String, &Value> {
    let mut idx = HashMap::new();
    for node in list(snapshot, "nodes") {
        for key in ["id", "path", "label"].map(|k| &node[k]).into_iter().filter(|k| truthy(k)) {
            idx.insert(pystr(key), node);
            idx.insert(pystr(key).to_lowercase(), node);
        }
    }
    idx
}

fn find<'a>(idx: &HashMap<String, &'a Value>, key: &str) -> Option<&'a Value> {
    idx.get(key).or_else(|| idx.get(&key.to_lowercase())).copied().filter(|n| truthy(n))
}

/// The receive functions an emitted event most likely calls on the next device.
fn event_to_receive(event: &str) -> &'static [&'static str] {
    match event {
        "InteractedWithEvent" => &["Trigger", "GrantItem", "Activate", "Play", "Show", "Teleport"],
        "PressedEvent" => &["Trigger", "GrantItem", "Activate"],
        "TriggeredEvent" => &["GrantItem", "Activate", "Play", "Show", "Teleport", "AddScore"],
        "ActivatedEvent" => &["GrantItem", "Play", "Show", "Teleport"],
        "AgentEntersEvent" => &["Trigger", "GrantItem", "Activate", "Teleport"],
        "SuccessEvent" => &["GrantItem", "Activate", "Play", "Show"],
        "SpawnedEvent" => &["GrantItem", "Show", "Activate"],
        _ => &[],
    }
}

/// `simulate_device_event`: propagate `event` from `device` through wired edges.
pub fn simulate_device_event(snapshot: &Value, device: &str, event: &str, max_depth: i64) -> Value {
    let idx = node_index(snapshot);
    let Some(start) = find(&idx, device) else {
        return json!({"ok": false, "error": format!("device not found in snapshot: {}", pyrepr(device)), "trace": [], "effects": []});
    };
    let event_name = if event.is_empty() { "InteractedWithEvent" } else { event }.trim().to_string();
    let mut queue = VecDeque::from([(pystr(&start["id"]), event_name.clone(), 0i64)]);
    let mut seen = HashSet::new();
    let (mut trace, mut effects) = (Vec::new(), Vec::new());
    while let Some((node_id, incoming, depth)) = queue.pop_front() {
        if depth > max_depth || !seen.insert((node_id.clone(), incoming.clone())) {
            continue;
        }
        let Some(node) = find(&idx, &node_id) else { continue };
        let (sem_key, sem) = resolve_semantics(&s(&node["class"]), &s(&node["kind"]));
        let (emits, receives) = (strings(&sem, "emits"), strings(&sem, "receives"));
        let device_name = if truthy(&node["label"]) { node["label"].clone() } else { json!(node_id) };
        let mut step = Map::new();
        for (k, v) in [("depth", json!(depth)), ("device", device_name.clone()), ("id", json!(node_id)), ("class", node["class"].clone()), ("kind", node["kind"].clone()), ("semantics", json!(sem_key)), ("incoming", json!(incoming)), ("emits", json!([])), ("effects", json!([]))] {
            step.insert(k.into(), v);
        }
        let has = |list: &[String], what: &str| list.iter().any(|x| x == what);
        let accepts = has(&receives, &incoming) || has(&receives, "*") || has(&emits, &incoming) || depth == 0 || sem_key == "verse_script" || sem_key == "unknown";
        if !accepts && depth > 0 {
            step.insert("skipped".into(), json!(true));
            step.insert("reason".into(), json!(format!("{sem_key} does not receive {}", pyrepr(&incoming))));
            trace.push(Value::Object(step));
            continue;
        }
        if depth > 0 || has(&receives, &incoming) {
            let mut applied = Vec::new();
            for eff in sem["effects"].as_array().into_iter().flatten() {
                effects.push(json!({"device": device_name, "kind": eff["kind"], "detail": eff["detail"]}));
                applied.push(eff.clone());
            }
            step.insert("effects".into(), json!(applied));
        }
        let first: Vec<String> = emits.iter().take(1).cloned().collect();
        let next_events: Vec<String> = if depth == 0 {
            if has(&emits, &incoming) || has(&emits, "*") || emits.is_empty() {
                if incoming.is_empty() { first } else { vec![incoming.clone()] }
            } else if first.is_empty() {
                vec![incoming.clone()]
            } else {
                first
            }
        } else {
            let out: Vec<String> = emits.iter().filter(|e| *e != "*").take(3).cloned().collect();
            if out.is_empty() && sem_key == "verse_script" { vec!["TriggeredEvent".into()] } else { out }
        };
        step.insert("emits".into(), json!(next_events));
        trace.push(Value::Object(step));
        for edge in list(snapshot, "edges") {
            if pystr(&edge["from"]) != node_id || !truthy(&edge["wired"]) || !truthy(&edge["to"]) {
                continue;
            }
            let target = s(&edge["to"]);
            let mut candidates: Vec<String> = Vec::new();
            for ev in &next_events {
                candidates.extend(event_to_receive(ev).iter().map(|c| c.to_string()));
                candidates.push(ev.clone());
            }
            if candidates.is_empty() {
                candidates = vec!["Trigger".into(), "Activate".into(), "GrantItem".into()];
            }
            let mut unique: Vec<String> = Vec::new();
            for c in candidates {
                if !unique.contains(&c) {
                    unique.push(c);
                }
            }
            let chosen = find(&idx, &target)
                .and_then(|t| {
                    let trecv = strings(&resolve_semantics(&s(&t["class"]), &s(&t["kind"])).1, "receives");
                    unique.iter().find(|c| trecv.is_empty() || trecv.contains(c) || trecv.iter().any(|r| r == "*")).cloned()
                })
                .unwrap_or_else(|| unique[0].clone());
            queue.push_back((target, chosen, depth + 1));
        }
    }
    let note = if !truthy(&snapshot["edges"]) {
        if s(&start["kind"]) == "verse_source" {
            "Source-only class (not placed). Sim cannot follow wiring until the device is in the level — open UEFN (UEFN MCP first), place + wire it, then Sim again."
        } else {
            "No wiring edges in snapshot — simulation is shallow."
        }
    } else {
        ""
    };
    let device = if truthy(&start["label"]) { start["label"].clone() } else { json!(device) };
    let (steps, effect_count) = (trace.len(), effects.len());
    json!({"ok": true, "device": device, "event": event_name, "trace": trace, "effects": effects, "steps": steps, "effect_count": effect_count, "note": note})
}

/// `device_graph_audit`: unwired refs, dangling targets, orphans, cycles, spawn pads.
pub fn device_graph_audit(snapshot: &Value) -> Value {
    let (nodes, edges) = (list(snapshot, "nodes"), list(snapshot, "edges"));
    let idx = node_index(snapshot);
    let wired = |e: &Value| truthy(&e["wired"]) && truthy(&e["to"]);
    let unwired: Vec<Value> = edges
        .iter()
        .filter(|e| e["wired"] == Value::Bool(false) || !truthy(&e["to"]))
        .map(|e| json!({"device": e["from"], "field": e["field"], "kind": e["kind"], "verse_type": e["verse_type"]}))
        .collect();
    let (mut incoming, mut outgoing, mut dangling) = (HashSet::new(), HashSet::new(), Vec::new());
    for edge in edges.iter().filter(|e| wired(e)) {
        let (frm, to) = (s(&edge["from"]), s(&edge["to"]));
        outgoing.insert(frm.clone());
        match find(&idx, &to) {
            Some(target) => {
                incoming.insert(pystr(&target["id"]));
            }
            None => dangling.push(json!({"from": frm, "to": to, "field": edge["field"], "kind": edge["kind"]})),
        }
    }
    let mut orphans = Vec::new();
    for node in nodes {
        let nid = s(&node["id"]);
        if incoming.contains(&nid) || outgoing.contains(&nid) {
            continue;
        }
        let cls = s(&node["class"]).to_lowercase();
        if ["spawner", "experience", "island"].iter().any(|w| cls.contains(w)) {
            continue;
        }
        orphans.push(json!({"id": nid, "label": node["label"], "class": node["class"], "kind": node["kind"]}));
    }
    let spawn_pads = nodes.iter().filter(|n| s(&n["class"]).to_lowercase().contains("spawner") || s(&n["label"]).to_lowercase().contains("spawn")).count();

    let (mut order, mut graph): (Vec<String>, HashMap<String, Vec<String>>) = (Vec::new(), HashMap::new());
    for edge in edges.iter().filter(|e| wired(e)) {
        let (frm, to) = (pystr(&edge["from"]), pystr(&edge["to"]));
        let tid = find(&idx, &to).map(|t| pystr(&t["id"])).unwrap_or(to);
        if !graph.contains_key(&frm) {
            order.push(frm.clone());
        }
        graph.entry(frm).or_default().push(tid);
    }
    struct Walk<'a> {
        graph: &'a HashMap<String, Vec<String>>,
        visiting: HashSet<String>,
        visited: HashSet<String>,
        cycles: Vec<Vec<String>>,
    }
    fn dfs(w: &mut Walk, node: &str, path: Vec<String>) {
        if w.visiting.contains(node) {
            if let Some(at) = path.iter().position(|p| p == node) {
                let mut cycle = path[at..].to_vec();
                cycle.push(node.to_string());
                w.cycles.push(cycle);
            }
            return;
        }
        if w.visited.contains(node) {
            return;
        }
        w.visiting.insert(node.to_string());
        let graph = w.graph;
        for next in graph.get(node).into_iter().flatten() {
            let mut deeper = path.clone();
            deeper.push(node.to_string());
            dfs(w, next, deeper);
        }
        w.visiting.remove(node);
        w.visited.insert(node.to_string());
    }
    let mut walk = Walk { graph: &graph, visiting: HashSet::new(), visited: HashSet::new(), cycles: Vec::new() };
    for n in &order {
        dfs(&mut walk, n, Vec::new());
    }
    let cycles = walk.cycles;

    let mut issues = Vec::new();
    for (severity, code, count) in [("error", "unwired_refs", unwired.len()), ("error", "dangling_targets", dangling.len()), ("warn", "orphan_devices", orphans.len()), ("warn", "cycles", cycles.len())] {
        if count > 0 {
            issues.push(json!({"severity": severity, "code": code, "count": count}));
        }
    }
    if spawn_pads == 0 {
        issues.push(json!({"severity": "warn", "code": "no_spawn_pads", "detail": "No player spawn pads found — MaxPlayers needs one pad per slot"}));
    }
    let count = |sev: &str| issues.iter().filter(|i| i["severity"] == sev).count();
    let summary = json!({"errors": count("error"), "warnings": count("warn")});
    json!({
        "ok": true, "issues": issues, "unwired": unwired, "dangling": dangling, "orphans": orphans,
        "cycles": cycles.iter().take(10).collect::<Vec<_>>(), "spawn_pad_count": spawn_pads,
        "node_count": nodes.len(), "edge_count": edges.len(), "summary": summary,
    })
}

static CLASS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(\w+)\s*(?:<[^>]*>\s*)*:=\s*class\s*\(\s*creative_device\b").expect("class regex"));
static EDITABLE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)@editable\b[^\n]*\n\s*(\w+)\s*:\s*([^\s=]+)").expect("editable regex"));

/// A folder's entries in the order Windows lists them (case-insensitive by name).
#[allow(clippy::disallowed_methods)]
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    out.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_uppercase()).unwrap_or_default());
    out
}

/// `Path.rglob("*.verse")`'s order (Python 3.12): the folder itself, then the folders as
/// `walk()` meets them (each folder's subfolders listed when it is reached), each folder's
/// `.verse` files in listing order.
#[allow(clippy::disallowed_methods)]
fn rglob_verse(top: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![top.to_path_buf()];
    let mut stack = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let subdirs: Vec<PathBuf> = entries(&dir).into_iter().filter(|p| p.is_dir()).collect();
        dirs.extend(subdirs.iter().cloned());
        stack.extend(subdirs.into_iter().rev());
    }
    dirs.iter()
        .flat_map(|d| entries(d).into_iter().filter(|p| p.is_file() && p.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().ends_with(".verse"))))
        .collect()
}

/// `scan_verse_devices_from_files`: every `creative_device` subclass in the project's
/// Verse files, with its `@editable` fields, as unplaced snapshot nodes.
#[allow(clippy::disallowed_methods)]
pub fn scan_verse_devices_from_files(project_root: &str) -> Value {
    let root = Path::new(project_root);
    let mut nodes = Vec::new();
    let mut seen = HashSet::new();
    for vroot in [root.join("Verse"), root.to_path_buf()] {
        if !vroot.is_dir() {
            continue;
        }
        for path in rglob_verse(&vroot) {
            if path.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().contains("digest")) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else { continue };
            // read_text: universal newlines.
            let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n");
            let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
            let found: Vec<regex::Captures> = CLASS_RE.captures_iter(&text).collect();
            for (at, m) in found.iter().enumerate() {
                let name = m[1].to_string();
                if !seen.insert(name.clone()) {
                    continue;
                }
                let start = m.get(0).map_or(0, |g| g.start());
                let end = found.get(at + 1).and_then(|n| n.get(0)).map_or(text.len(), |g| g.start());
                let mut editables = Map::new();
                for em in EDITABLE_RE.captures_iter(&text[start..end]) {
                    let field = em[1].to_string();
                    editables.insert(field.clone(), json!({"field": field, "verse_type": em[2].trim_end_matches(',')}));
                }
                nodes.push(json!({
                    "id": format!("verse://{rel}#{name}"), "label": name, "class": name, "kind": "verse_source",
                    "path": "", "verse_source": rel, "editables": editables, "placed": false,
                }));
            }
        }
    }
    let count = nodes.len();
    json!({"nodes": nodes, "edges": [], "count": count, "source": "workspace"})
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_button_wired_to_a_granter_grants_the_item() {
        let snap = json!({"nodes": [{"id": "b", "label": "Btn", "class": "BP_Creative_Button_C"}, {"id": "g", "class": "Item_Granter_Device"}],
                          "edges": [{"from": "b", "to": "g", "wired": true}]});
        let out = super::simulate_device_event(&snap, "btn", "InteractedWithEvent", 12);
        assert_eq!(out["effect_count"], 1);
        assert_eq!(out["trace"][1]["incoming"], "GrantItem");
        let audit = super::device_graph_audit(&snap);
        assert_eq!(audit["issues"], json!([{"severity": "warn", "code": "no_spawn_pads", "detail": "No player spawn pads found — MaxPlayers needs one pad per slot"}]));
    }

    #[test]
    fn a_wired_loop_is_one_cycle() {
        let snap = json!({"nodes": [{"id": "a"}, {"id": "b"}], "edges": [{"from": "a", "to": "b", "wired": true}, {"from": "b", "to": "a", "wired": true}]});
        assert_eq!(super::device_graph_audit(&snap)["cycles"], json!([["a", "b", "a"]]));
    }
}
