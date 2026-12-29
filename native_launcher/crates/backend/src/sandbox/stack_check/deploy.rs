//! A service's `deploy` key: its limits become Ducky's caps.

use serde_json::{Map, Value};

use super::{keys, object_or_none, Ctx};

const DEPLOY: &[&str] = &[
    "mode", "replicas", "resources", "restart_policy", "placement", "update_config", "rollback_config", "endpoint_mode", "labels",
];
/// Only a cluster of machines reads these.
const CLUSTER_ONLY: &[&str] = &["placement", "update_config", "rollback_config", "endpoint_mode", "labels"];
const RESOURCES: &[&str] = &["limits", "reservations"];
const LIMITS: &[&str] = &["memory", "cpus", "pids"];
const RESERVATIONS: &[&str] = &["memory", "cpus", "devices", "generic_resources"];
const RESTART: &[&str] = &["condition", "delay", "max_attempts", "window"];
/// A failing service is started again this often, then it stays down (the VM sleeps when idle).
const MAX_TRIES: u64 = 10;

type Read = fn(&Value) -> Option<f64>;

/// Takes `deploy` out of each service, its limits written as the service's own keys.
pub fn check(model: &mut Value, _ctx: &Ctx, notes: &mut Vec<String>) -> Result<(), String> {
    for (name, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        let Some(service) = service.as_object_mut() else { continue };
        let Some(deploy) = service.remove("deploy") else { continue };
        object_or_none(Some(&deploy), "deploy")?;
        keys(&deploy, DEPLOY, "deploy.")?;
        mode(name, &deploy, notes)?;
        resources(name, service, &deploy, notes)?;
        restart(name, service, &deploy, notes)?;
        // `replicas` was `scale::check`'s to decide; it ran before.
        for key in CLUSTER_ONLY.iter().filter(|key| deploy.get(**key).is_some_and(|v| !empty(v))) {
            notes.push(format!("{name}: deploy.{key} is not used: it is for a cluster of machines."));
        }
    }
    Ok(())
}

fn mode(name: &str, deploy: &Value, notes: &mut Vec<String>) -> Result<(), String> {
    match deploy.get("mode") {
        None | Some(Value::Null) => Ok(()),
        Some(mode) => match mode.as_str().unwrap_or_default() {
            "" | "replicated" => Ok(()),
            "global" => {
                notes.push(format!("{name}: deploy.mode global is one container here: there is one machine."));
                Ok(())
            }
            job @ ("replicated-job" | "global-job") => {
                Err(format!("deploy.mode not allowed: {job} (run {name} as a one-off job of the stack instead)"))
            }
            _ => Err(format!("deploy.mode not allowed: {mode}")),
        },
    }
}

fn resources(name: &str, service: &mut Map<String, Value>, deploy: &Value, notes: &mut Vec<String>) -> Result<(), String> {
    let none = Value::Null;
    let resources = deploy.get("resources").unwrap_or(&none);
    object_or_none(Some(resources), "deploy.resources")?;
    keys(resources, RESOURCES, "deploy.resources.")?;

    let held = resources.get("reservations").unwrap_or(&none);
    object_or_none(Some(held), "deploy.resources.reservations")?;
    keys(held, RESERVATIONS, "deploy.resources.reservations.")?;
    if let Some(devices) = held.get("devices").filter(|d| !empty(d)) {
        let text = devices.to_string().to_lowercase();
        return Err(if ["gpu", "nvidia", "cuda", "amd.com"].iter().any(|word| text.contains(word)) {
            format!("deploy.resources.reservations.devices not allowed: {name} asks for a GPU (allow it for this project in the GPU card, then take this part out of the file)")
        } else {
            format!("deploy.resources.reservations.devices not allowed: {name} asks for a device")
        });
    }
    if !empty(held) {
        notes.push(format!("{name}: deploy.resources.reservations is not used: Ducky reserves nothing ahead."));
    }

    let limits = resources.get("limits").unwrap_or(&none);
    object_or_none(Some(limits), "deploy.resources.limits")?;
    keys(limits, LIMITS, "deploy.resources.limits.")?;
    let moves: [(&str, &str, Read); 3] = [("memory", "mem_limit", bytes), ("cpus", "cpus", number), ("pids", "pids_limit", number)];
    for (from, to, read) in moves {
        let Some(limit) = limits.get(from).filter(|v| !v.is_null()) else { continue };
        let asked = read(limit).ok_or_else(|| format!("deploy.resources.limits.{from} is not a number of {name}: {limit}"))?;
        // 0 and -1 mean 'no limit' to Compose: nothing to carry over, Ducky's own cap stays.
        if asked <= 0.0 {
            continue;
        }
        // Both ways to write it: the lower one counts.
        let own = service.get(to).and_then(read).filter(|n| *n > 0.0);
        if own.is_none_or(|n| asked < n) {
            service.insert(to.into(), limit.clone());
        }
    }
    Ok(())
}

/// The word Compose 5 writes into `restart` for this policy: there the policy wins over the
/// file's own `restart`. It writes none for a policy without a condition or, at `any`, with a
/// number of tries.
fn written_by_compose(own: &str, policy: &Value) -> bool {
    match policy.get("condition").and_then(Value::as_str).unwrap_or_default() {
        "none" => own == "no",
        "any" => own == "always" && policy.get("max_attempts").is_none_or(Value::is_null),
        "on-failure" => own == "on-failure" || own.starts_with("on-failure:"),
        _ => false,
    }
}

/// A `restart` that is there already stays: Compose's own word for the policy, or the file's
/// where the policy names none. `service_keys::check` holds either to its tries.
fn restart(name: &str, service: &mut Map<String, Value>, deploy: &Value, notes: &mut Vec<String>) -> Result<(), String> {
    let Some(policy) = deploy.get("restart_policy").filter(|p| !p.is_null()) else { return Ok(()) };
    object_or_none(Some(policy), "deploy.restart_policy")?;
    keys(policy, RESTART, "deploy.restart_policy.")?;
    let tries = match policy.get("max_attempts") {
        None | Some(Value::Null) => MAX_TRIES,
        Some(given) => match given.as_u64().ok_or_else(|| format!("deploy.restart_policy.max_attempts is not a number: {given}"))? {
            0 => MAX_TRIES,
            n => n.min(MAX_TRIES),
        },
    };
    let condition = policy.get("condition").and_then(Value::as_str).unwrap_or("any");
    let rule = match condition {
        "none" => "no".to_string(),
        "on-failure" | "any" | "" => format!("on-failure:{tries}"),
        other => return Err(format!("deploy.restart_policy.condition not allowed: {other}")),
    };
    if let Some(own) = service.get("restart").and_then(Value::as_str).filter(|own| !own.is_empty()) {
        if written_by_compose(own, policy) {
            return Ok(());
        }
        notes.push(format!("{name}: deploy.restart_policy is not used: the service has its own restart."));
        return Ok(());
    }
    if rule != "no" {
        notes.push(format!("{name}: its restart policy runs as at most {tries} tries on failure."));
    }
    service.insert("restart".into(), Value::String(rule));
    Ok(())
}

/// Nothing in it: Compose writes `"placement": {}` for a file that says nothing about it.
fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.values().all(empty),
        _ => false,
    }
}

/// A number, or a number written as text.
pub(super) fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.trim().parse().ok()).filter(|n: &f64| n.is_finite())
}

/// A size in bytes as Compose reads it: `512M`, `1.5gb`, `64KiB`, `"1048576"` or a number.
pub(super) fn bytes(value: &Value) -> Option<f64> {
    let Some(text) = value.as_str() else { return number(value) };
    let text = text.trim().to_ascii_lowercase();
    let text = text.strip_suffix("ib").or_else(|| text.strip_suffix('b')).unwrap_or(&text);
    let (digits, unit) = match text.chars().last()? {
        'k' => (&text[..text.len() - 1], 1024f64),
        'm' => (&text[..text.len() - 1], 1024f64.powi(2)),
        'g' => (&text[..text.len() - 1], 1024f64.powi(3)),
        't' => (&text[..text.len() - 1], 1024f64.powi(4)),
        _ => (text, 1.0),
    };
    digits.trim().parse::<f64>().ok().map(|n| n * unit).filter(|n| n.is_finite())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The service after the check, and the notes.
    fn run(service: Value) -> Result<(Value, Vec<String>), String> {
        let root = std::env::temp_dir();
        let (mut model, mut notes) = (json!({"name": "shop", "services": {"api": service}}), Vec::new());
        check(&mut model, &Ctx { root: &root, joined: &[], volumes: &[] }, &mut notes)?;
        Ok((model["services"]["api"].clone(), notes))
    }

    #[test]
    fn deploy_limits_are_the_caps() {
        let (service, notes) = run(json!({"image": "a", "deploy": {
            "placement": {}, "resources": {"limits": {"memory": "512M", "cpus": 0.5, "pids": 100}}}})).unwrap();
        assert_eq!(service, json!({"image": "a", "mem_limit": "512M", "cpus": 0.5, "pids_limit": 100}));
        assert!(notes.is_empty(), "Compose's own empty parts are no news: {notes:?}");
        // No limit asked: nothing is written, so Ducky's own cap is filled in later.
        let (service, _) = run(json!({"image": "a", "deploy": {"resources": {"limits": {"memory": "0", "pids": -1}}}})).unwrap();
        assert_eq!(service, json!({"image": "a"}));
        assert!(run(json!({"deploy": {"resources": {"limits": {"memory": "lots"}}}})).unwrap_err().starts_with("deploy.resources.limits.memory"));
        assert_eq!(run(json!({"deploy": {"resources": {"limits": {"swap": 1}}}})).unwrap_err(), "compose key not allowed: deploy.resources.limits.swap");
    }

    #[test]
    fn both_forms_take_the_lower() {
        let limits = |memory: &str, cpus: Value| json!({"resources": {"limits": {"memory": memory, "cpus": cpus}}});
        let (service, _) = run(json!({"mem_limit": "1073741824", "cpus": 0.5, "deploy": limits("512M", json!("2"))})).unwrap();
        assert_eq!(service, json!({"mem_limit": "512M", "cpus": 0.5}));
        let (service, _) = run(json!({"mem_limit": "256m", "cpus": 4, "deploy": limits("1g", json!("1.5"))})).unwrap();
        assert_eq!(service, json!({"mem_limit": "256m", "cpus": "1.5"}));
        // 0 is 'no limit', not the lowest one.
        let (service, _) = run(json!({"mem_limit": "0", "cpus": 0, "deploy": limits("1g", json!(1))})).unwrap();
        assert_eq!(service, json!({"mem_limit": "1g", "cpus": 1}));
    }

    #[test]
    fn a_restart_policy_is_ten_tries_at_most() {
        for (policy, want) in [
            (json!({"condition": "none"}), "no"),
            (json!({"condition": "on-failure"}), "on-failure:10"),
            (json!({"condition": "any", "delay": "5s", "window": "2m0s"}), "on-failure:10"),
            (json!({}), "on-failure:10"),
            (json!({"condition": "on-failure", "max_attempts": 3}), "on-failure:3"),
            (json!({"condition": "any", "max_attempts": 500}), "on-failure:10"),
            (json!({"condition": "any", "max_attempts": 0}), "on-failure:10"),
        ] {
            let (service, _) = run(json!({"deploy": {"restart_policy": policy}})).unwrap();
            assert_eq!(service["restart"], want, "{policy}");
        }
        let (service, notes) = run(json!({"restart": "no", "deploy": {"restart_policy": {"condition": "any"}}})).unwrap();
        assert_eq!(service["restart"], "no");
        assert!(notes[0].contains("its own restart"), "{notes:?}");
        assert!(run(json!({"deploy": {"restart_policy": {"condition": "always"}}})).is_err());
    }

    #[test]
    fn the_restart_compose_wrote_for_the_policy_is_not_called_the_files_own() {
        // What 5.8.1 prints for each: `restart` is the policy's, beside the policy.
        for (condition, own) in [("any", "always"), ("none", "no"), ("on-failure", "on-failure"), ("on-failure", "on-failure:3")] {
            let (service, notes) = run(json!({"restart": own, "deploy": {"restart_policy": {"condition": condition}}})).unwrap();
            assert_eq!((service["restart"].as_str(), notes.len()), (Some(own), 0), "{condition}: {notes:?}");
        }
        // No condition, or `any` with a number of tries: 5.8.1 writes none.
        for (own, policy) in [("no", json!({"delay": "5s"})), ("always", json!({"condition": "any", "max_attempts": 3}))] {
            let (service, notes) = run(json!({"restart": own, "deploy": {"restart_policy": policy}})).unwrap();
            assert!(service["restart"] == own && notes[0].contains("its own restart"), "{notes:?}");
        }
    }

    #[test]
    fn a_job_mode_names_one_off_jobs() {
        for mode in ["replicated-job", "global-job"] {
            let said = run(json!({"deploy": {"mode": mode}})).unwrap_err();
            assert!(said.contains(mode) && said.contains("one-off job"), "{said}");
        }
        for mode in ["replicated", "global"] {
            assert_eq!(run(json!({"image": "a", "deploy": {"mode": mode}})).unwrap().0, json!({"image": "a"}));
        }
    }

    #[test]
    fn a_gpu_reservation_names_the_gpu_card() {
        let gpu = json!({"resources": {"reservations": {"devices": [{"capabilities": ["gpu"], "driver": "nvidia", "count": -1}]}}});
        assert!(run(json!({"deploy": gpu})).unwrap_err().contains("GPU card"));
        let other = json!({"resources": {"reservations": {"devices": [{"capabilities": ["tpu"]}]}}});
        assert!(run(json!({"deploy": other})).unwrap_err().starts_with("deploy.resources.reservations.devices not allowed"));
    }

    #[test]
    fn cluster_keys_go_with_a_note_each() {
        let (service, notes) = run(json!({"image": "a", "deploy": {
            "labels": {"a": "b"}, "endpoint_mode": "vip", "update_config": {"parallelism": 2},
            "placement": {"constraints": ["node.role == manager"]}, "resources": {"reservations": {"memory": "1g"}}}})).unwrap();
        assert_eq!(service, json!({"image": "a"}));
        assert_eq!(notes.len(), 5, "{notes:?}");
        assert_eq!(run(json!({"deploy": {"privileged": true}})).unwrap_err(), "compose key not allowed: deploy.privileged");
        assert!(run(json!({"deploy": "x"})).is_err());
    }

    #[test]
    fn sizes_are_read_as_compose_reads_them() {
        for (text, want) in [("512M", 536_870_912.0), ("1.5gb", 1_610_612_736.0), ("64KiB", 65_536.0), ("100b", 100.0), ("1048576", 1_048_576.0)] {
            assert_eq!(bytes(&json!(text)), Some(want), "{text}");
        }
        assert_eq!(bytes(&json!(1024)), Some(1024.0));
        for odd in ["", "b", "m", "ten", "1x", "inf"] {
            assert_eq!(bytes(&json!(odd)), None, "{odd}");
        }
    }
}
