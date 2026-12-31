//! Copies of a service (`scale`, `deploy.replicas`) and its hooks (`post_start`, `pre_stop`, `pre_start`).
//!
//! The pinned Compose (5.8.1) starts the copies itself (`<project>-worker-1` … `-3`, each a
//! row, a log and a meter of its own) and runs `post_start` and `pre_stop`. `pre_start` is
//! another thing: each step is a container of its own, with its own image, volumes and rights,
//! which Compose makes past every check here. A file with it is refused by name, so no such
//! container runs unchecked and no service starts without its step.

#![allow(clippy::disallowed_methods)] // sync code; `tab` only hands it to spawn_blocking

use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{keys, Ctx};
use crate::api::Api;
use crate::sandbox::panel::{refusal, unsupported};
use crate::sandbox::run_options::lasting_host_name;
use crate::sandbox::vm::stacks::{self, Runner, Stack, Stacks};
use crate::sandbox::{inventory, platform_notice, resource_control};

/// The service keys this file checks and leaves in the model.
pub const SERVICE: &[&str] = &["scale", "post_start", "pre_stop"];
const HOOK: &[&str] = &["command", "user", "privileged", "working_dir", "environment"];
pub const MOST_COPIES: u64 = 5;
const UP_SECONDS: u64 = 900;

/// A memory size as Compose writes it (`"536870912"`, `512m`, `1g`), in MB; None for none.
pub fn mem_mb(value: &Value) -> Option<u64> {
    let text = value.as_str().map_or_else(|| value.as_u64().map(|n| n.to_string()), |text| Some(text.trim().to_ascii_lowercase()))?;
    let text = text.strip_suffix('b').unwrap_or(&text);
    let (number, bytes) = match text.char_indices().last()? {
        (at, 'k') => (&text[..at], 1u64 << 10),
        (at, 'm') => (&text[..at], 1 << 20),
        (at, 'g') => (&text[..at], 1 << 30),
        _ => (text, 1),
    };
    let size = number.trim().parse::<f64>().ok().filter(|n| *n > 0.0)? * bytes as f64;
    Some((size / 1_048_576.0).ceil() as u64)
}

/// How many copies a checked service runs. Its caps count for each.
pub fn copies(service: &Value) -> u64 {
    service.get("scale").and_then(Value::as_u64).unwrap_or(1)
}

fn count(value: Option<&Value>, name: &str) -> Result<Option<u64>, String> {
    match value.filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => match v.as_u64().filter(|n| (1..=MOST_COPIES).contains(n)) {
            Some(n) => Ok(Some(n)),
            None => Err(format!("copies not allowed: {name} asks for {v} (1 to {MOST_COPIES})")),
        },
    }
}

/// A port of the PC the file fixes; two copies can't share it.
pub fn fixed_port(service: &Value) -> Option<String> {
    service.get("ports")?.as_array()?.iter().find_map(|port| {
        let published = match port.get("published")? {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        (!matches!(published.as_str(), "" | "0" | "null")).then_some(published)
    })
}

fn copies_fit(name: &str, service: &Value, copies: u64) -> Result<(), String> {
    match fixed_port(service).filter(|_| copies > 1) {
        Some(port) => Err(format!("copies not allowed: {name} has the fixed port {port}, which only one copy can have; leave the PC's port out of the file")),
        None => Ok(()),
    }
}

/// `post_start` and `pre_stop`: commands in the running container, as the service's own user.
fn hooks(name: &str, service: &Value) -> Result<(), String> {
    if service.get("pre_start").is_some_and(|v| !v.is_null()) {
        return Err(format!("compose key not allowed: pre_start (its steps run in containers of their own, which Ducky doesn't check; make the step a service, and let {name} depend on it with condition service_completed_successfully)"));
    }
    for key in ["post_start", "pre_stop"] {
        let steps = match service.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::Array(steps)) => steps,
            Some(_) => return Err(format!("{key} must be long-form: a list of steps")),
        };
        for step in steps {
            if !step.is_object() {
                return Err(format!("{key} must be long-form: each step has a command"));
            }
            keys(step, HOOK, &format!("{key}."))?;
            if step.get("privileged").is_some_and(|v| !v.is_null() && *v != false) {
                return Err(format!("compose key not allowed: {key}.privileged"));
            }
            let user = step.get("user").and_then(Value::as_str).unwrap_or_default();
            if !user.is_empty() && user != service.get("user").and_then(Value::as_str).unwrap_or_default() {
                return Err(format!("compose key not allowed: {key}.user (a step runs as {name}'s own user)"));
            }
        }
    }
    Ok(())
}

/// Runs before `deploy::check`, which takes `deploy` out.
pub fn check(model: &mut Value, _ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    for (name, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        hooks(name, service)?;
        let own = count(service.get("scale"), name)?;
        let deployed = count(service.pointer("/deploy/replicas"), name)?;
        if let (Some(own), Some(deployed)) = (own, deployed) {
            if own != deployed {
                return Err(format!("copies not allowed: {name} has scale {own} and deploy.replicas {deployed}; they must be the same"));
            }
        }
        if let Some(deploy) = service.get_mut("deploy").and_then(Value::as_object_mut) {
            deploy.remove("replicas");
        }
        let Some(copies) = own.or(deployed) else { continue };
        copies_fit(name, service, copies)?;
        service["scale"] = json!(copies);
        if copies > 1 {
            // `deploy::check` comes later: its limit is read where the file has it.
            let each = service.pointer("/deploy/resources/limits/memory").and_then(mem_mb).or_else(|| service.get("mem_limit").and_then(mem_mb));
            notes.push(match each {
                Some(mb) => format!("{name} × {copies}, {mb} MB each"),
                None => format!("{name} × {copies}, each with the usual limits"),
            });
        }
    }
    Ok(())
}

/// Right before a stack starts: what the checked `model` still needs for its copies and hooks.
/// Compose itself makes the copies and runs the hooks, so the model stays as it was checked;
/// a copy that no longer fits its ports (the model was changed since) stops the start.
pub fn apply(_chat: &str, model: &mut Value) -> Result<Vec<String>, String> {
    for (name, service) in model.get("services").and_then(Value::as_object).into_iter().flatten() {
        hooks(name, service)?;
        count(service.get("scale"), name)?;
        copies_fit(name, service, copies(service))?;
    }
    Ok(Vec::new())
}

// ---------------------------------------------------------------- the tab's copies

/// Runs `copies` of `service`: the stack's checked copy with the new number, stored as a new
/// checked copy, and only that service brought to it (`up --no-deps`). The ledger then points
/// at the new copy, so a later start keeps the number.
fn set_copies(all: &Stacks, runner: &dyn Runner, budget_mb: u64, stack: Stack, service: &str, wanted: u64) -> Result<Value, Value> {
    let invalid = |why: String| refusal("invalid", why, None);
    let text = all.read_checked(&stack.digest).map_err(|why| refusal("stale_generation", why, None))?;
    let mut model: Value = serde_json::from_str(&text).map_err(|why| invalid(why.to_string()))?;
    let Some(def) = model.get_mut("services").and_then(|services| services.get_mut(service)) else {
        return Err(refusal("not_found", format!("The stack '{}' has no service '{service}'.", stack.name), None));
    };
    count(Some(&json!(wanted)), service).and_then(|_| copies_fit(service, def, wanted)).map_err(invalid)?;
    let each = def.get("mem_limit").and_then(mem_mb);
    if let Some(needed) = each.map(|mb| mb * wanted).filter(|mb| budget_mb > 0 && *mb > budget_mb) {
        return Err(refusal("over_budget", format!("{wanted} copies of {service} may use {needed} MB, and all containers together have {budget_mb} MB."), Some("Take fewer copies, or raise the containers budget in the Limits dialog.")));
    }
    // The name it has as a single copy (`service_keys::keep_host_name`) can't be all of theirs.
    if wanted > 1 && def.get("hostname").and_then(Value::as_str) == lasting_host_name(service).as_deref() {
        def.as_object_mut().map(|def| def.remove("hostname"));
    }
    def["scale"] = json!(wanted);
    let digest = all.store_checked(&model).map_err(invalid)?;
    let checked = all.read_checked(&digest).map_err(invalid)?;
    let args: Vec<String> = ["-p", stack.project.as_str(), "-f", "-", "up", "-d", "--no-build", "--pull", "never", "--no-deps", service].map(str::to_string).to_vec();
    runner.compose(&args, Some(checked.as_bytes()), UP_SECONDS).map_err(|why| refusal("failed", format!("{service} did not change: {why}"), None))?;
    let name = stack.name.clone();
    all.record_up(Stack { digest, ..stack }).map_err(invalid)?;
    Ok(json!({"ok": true, "stack": name, "service": service, "copies": wanted, "memory_mb": each.map(|mb| mb * wanted)}))
}

/// The tab's `sandbox_stack_scale(project, service, copies)`.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Map<String, Value>) -> Value {
    if name != "sandbox_stack_scale" {
        return unsupported(name);
    }
    if let Some(later) = platform_notice::later_here("scale") {
        return later;
    }
    let field = |key: &str| args.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    let (chat, project, service) = (field("chat_id"), field("project"), field("service"));
    let wanted = args.get("copies").and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())).unwrap_or(0);
    let work = move || -> Result<Value, Value> {
        let all = stacks::production().map_err(|why| refusal("unknown", why, None))?;
        let stack = all.mine(&chat).into_iter().find(|s| s.name == project || s.project == project).ok_or_else(|| refusal("not_found", format!("No stack '{project}' is up in this chat."), Some("Start the project first.")))?;
        let runner = stacks::live_runner(&chat).map_err(|why| refusal("disconnected", why, Some("Start the project first.")))?;
        let done = set_copies(all, &runner, resource_control::budgets().containers.memory_mb, stack, &service, wanted);
        inventory::services_changed();
        done
    };
    tokio::task::spawn_blocking(move || work().unwrap_or_else(|refused| refused)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;

    fn checked(service: Value) -> Result<(Value, Vec<String>), String> {
        let mut model = json!({"services": {"worker": service}});
        let mut notes = Vec::new();
        check(&mut model, &Ctx { root: Path::new("/"), joined: &[], volumes: &[] }, &mut notes)?;
        Ok((model["services"]["worker"].take(), notes))
    }

    #[test]
    fn three_copies_share_the_name() {
        let (worker, notes) = checked(json!({"image": "w", "deploy": {"replicas": 3, "resources": {"limits": {"memory": "536870912"}}}})).unwrap();
        assert_eq!(worker["scale"], 3, "one service, which Compose starts as worker-1 to worker-3");
        assert!(worker["deploy"].get("replicas").is_none());
        assert_eq!(notes, ["worker × 3, 512 MB each"]);
        assert_eq!(copies(&worker), 3);
        assert_eq!(copies(&json!({"image": "w"})), 1);
        for wrong in [json!({"scale": 0}), json!({"scale": 6}), json!({"scale": 2, "deploy": {"replicas": 3}})] {
            assert!(checked(wrong.clone()).unwrap_err().starts_with("copies not allowed"), "{wrong}");
        }
        assert!(checked(json!({"scale": 2, "deploy": {"replicas": 2}})).is_ok());
    }

    #[test]
    fn a_fixed_port_with_two_copies_is_refused() {
        let with = |port: Value, copies: u64| checked(json!({"scale": copies, "ports": [port]}));
        assert!(with(json!({"target": 80, "published": "8080"}), 2).unwrap_err().contains("fixed port 8080"));
        assert!(with(json!({"target": 80, "published": "8080"}), 1).is_ok());
        assert!(with(json!({"target": 80}), 2).is_ok(), "each copy gets a free one");
        assert!(apply("c", &mut json!({"services": {"w": {"scale": 2, "ports": [{"target": 80, "published": "8080"}]}}})).is_err());
    }

    #[test]
    fn a_privileged_hook_is_refused() {
        let hook = |key: &str, step: Value| checked(json!({"user": "app", key: [step]}));
        assert!(hook("post_start", json!({"command": ["warm"]})).is_ok());
        assert!(hook("pre_stop", json!({"command": ["drain"], "user": "app", "privileged": false})).is_ok());
        assert_eq!(hook("post_start", json!({"command": ["x"], "privileged": true})).unwrap_err(), "compose key not allowed: post_start.privileged");
        assert!(hook("pre_stop", json!({"command": ["x"], "user": "root"})).unwrap_err().starts_with("compose key not allowed: pre_stop.user"));
        assert_eq!(hook("post_start", json!({"command": ["x"], "volumes": []})).unwrap_err(), "compose key not allowed: post_start.volumes");
    }

    #[test]
    fn a_failed_step_before_start_stops_the_service() {
        // A step is a container nobody checked: the file is refused by name, so nothing starts
        // as if the step had passed.
        assert!(checked(json!({"pre_start": [{"command": ["false"]}]})).unwrap_err().starts_with("compose key not allowed: pre_start"));
        // As Compose 5.8.1 writes one with an image and a folder of its own.
        let own = json!({"user": "app", "pre_start": [{"command": ["./seed"], "entrypoint": null, "image": "tool:1", "networks": {"default": null}, "user": "app", "volumes": [{"type": "bind", "source": "/etc", "target": "/c", "bind": {}}], "per_replica": true}]});
        assert!(checked(own).unwrap_err().contains("service_completed_successfully"));
        assert!(apply("c", &mut json!({"services": {"w": {"pre_start": [{"command": ["false"]}]}}})).is_err());
    }

    #[test]
    fn a_size_reads_as_compose_writes_it() {
        for (text, mb) in [(json!("536870912"), Some(512)), (json!("512m"), Some(512)), (json!("1g"), Some(1024)), (json!("1.5gb"), Some(1536)), (json!(1048576), Some(1)), (json!(""), None), (json!("0"), None), (Value::Null, None)] {
            assert_eq!(mem_mb(&text), mb, "{text}");
        }
    }

    struct Compose(Mutex<Vec<(Vec<String>, Value)>>);
    impl Runner for Compose {
        fn resolve(&self, _: &Path, _: &str) -> Result<String, String> {
            unreachable!()
        }
        fn compose(&self, args: &[String], stdin: Option<&[u8]>, _: u64) -> Result<String, String> {
            self.0.lock().unwrap().push((args.to_vec(), serde_json::from_slice(stdin.unwrap()).unwrap()));
            Ok(String::new())
        }
        fn volume_create(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            unreachable!()
        }
    }

    #[test]
    fn the_tab_changes_one_service_and_the_ledger_keeps_it() {
        let root = std::env::temp_dir().join(format!("ducky-scale-{}", crate::api::uuid4()));
        let all = Stacks::open(&root).unwrap();
        let digest = all.store_checked(&json!({"services": {"worker": {"image": "w", "mem_limit": "512m", "hostname": "worker"}, "web": {"image": "n", "ports": [{"published": "8080"}]}}})).unwrap();
        let stack = Stack { chat: "c".into(), name: "shop".into(), project: "ducky-1-shop".into(), digest: digest.clone(), file: String::new(), services: vec!["worker".into(), "web".into()] };
        all.record_up(stack.clone()).unwrap();
        let runner = Compose(Mutex::new(Vec::new()));
        let set = |service: &str, copies: u64| set_copies(&all, &runner, 2048, stack.clone(), service, copies);
        assert_eq!(set("web", 2).unwrap_err()["code"], "invalid");
        assert_eq!(set("worker", 6).unwrap_err()["code"], "invalid");
        assert_eq!(set("worker", 5).unwrap_err()["code"], "over_budget", "2560 of 2048 MB");
        assert!(runner.0.lock().unwrap().is_empty());
        assert_eq!(set("worker", 3).unwrap()["memory_mb"], 1536);
        let ran = runner.0.lock().unwrap().pop().unwrap();
        assert_eq!(ran.0.last().unwrap(), "worker");
        assert_eq!(ran.1["services"]["worker"]["scale"], 3);
        assert!(ran.1["services"]["worker"].get("hostname").is_none(), "three copies, three names");
        assert_ne!(all.get("c", "shop").unwrap().digest, digest);
        let _ = std::fs::remove_dir_all(&root);
    }
}
