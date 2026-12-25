//! The walls every service gets, as a single container has them. Runs last.
//!
//! What stays different on purpose: a stack has a network of its own, where its services find
//! each other by name, and Compose's higher `oom_score_adj` only makes a service the first to
//! go when memory runs out. Capabilities, seccomp and restart are the same on both.

use serde_json::{json, Value};

use super::super::vm::caps::CapsLevel;
use super::super::vm::run_image::PIDS_LIMIT;
use super::{deploy, Ctx};

/// No program in a service gains rights it wasn't started with (`sudo`, setuid files).
/// Written over whatever the file says, so nothing in it can switch this off.
pub fn check(model: &mut Value, _ctx: &Ctx, _notes: &mut Vec<String>) -> Result<(), String> {
    for (_, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        if let Some(service) = service.as_object_mut() {
            service.insert("security_opt".into(), json!(["no-new-privileges:true"]));
        }
    }
    Ok(())
}

/// The caps `caps::limit_flags` gives a single container, for each service of a checked copy
/// that has its `mem_limit` by now: `cpus` where the file names none, the process limit, and no
/// swap beyond the memory. Not part of [`check`], which doesn't know the level: at `Watched`
/// the engine refuses a container with any cap, so the model stays as it is.
pub fn hold_caps(level: CapsLevel, model: &mut Value, cpus: f64) {
    if level == CapsLevel::Watched {
        return;
    }
    for (_, service) in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        let Some(service) = service.as_object_mut() else { continue };
        for (key, cap) in [("cpus", json!(cpus)), ("pids_limit", json!(PIDS_LIMIT))] {
            // 0 and -1 are 'no limit' to Compose.
            if !service.get(key).and_then(deploy::number).is_some_and(|n| n > 0.0) {
                service.insert(key.into(), cap);
            }
        }
        if let Some(memory) = service.get("mem_limit").filter(|m| deploy::bytes(m).is_some_and(|n| n > 0.0)).cloned() {
            service.insert("memswap_limit".into(), memory);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::check_with;
    use super::*;

    #[test]
    fn every_service_gets_no_new_privileges() {
        let root = std::env::temp_dir();
        let model = json!({"name": "shop", "services": {"web": {"image": "nginx"}, "db": {"image": "postgres:16", "cap_drop": ["ALL"]}}});
        let (checked, _) = check_with(&model, &Ctx { root: &root, joined: &[], volumes: &[] }).unwrap();
        for name in ["web", "db"] {
            assert_eq!(checked["services"][name]["security_opt"], json!(["no-new-privileges:true"]), "{name}");
        }
        assert_eq!(checked["services"]["db"]["cap_drop"], json!(["ALL"]), "the file's own walls stay");
    }

    #[test]
    fn a_file_cannot_switch_it_off() {
        let root = std::env::temp_dir();
        let ctx = Ctx { root: &root, joined: &[], volumes: &[] };
        for given in [json!(["no-new-privileges:false"]), json!(["seccomp=unconfined"]), json!([]), Value::Null] {
            let model = json!({"name": "shop", "services": {"web": {"image": "nginx", "security_opt": given}}});
            // Refused by the key check, or passed with the wall in place: never passed without it.
            if let Ok((checked, _)) = check_with(&model, &ctx) {
                assert_eq!(checked["services"]["web"]["security_opt"], json!(["no-new-privileges:true"]), "{given}");
            }
            // And this check alone holds it too.
            let mut alone = model.clone();
            check(&mut alone, &ctx, &mut Vec::new()).unwrap();
            assert_eq!(alone["services"]["web"]["security_opt"], json!(["no-new-privileges:true"]), "{given}");
        }
    }

    #[test]
    fn a_service_is_capped_as_a_single_container() {
        let given = json!({"services": {
            "web": {"mem_limit": "512m"},
            "db": {"mem_limit": "1073741824", "cpus": 0.5, "pids_limit": 100, "memswap_limit": "8g"},
            "job": {"cpus": 0, "pids_limit": -1}}});
        for level in [CapsLevel::Each, CapsLevel::Total] {
            let mut model = given.clone();
            hold_caps(level, &mut model, 1.0);
            assert_eq!(model["services"], json!({
                "web": {"mem_limit": "512m", "memswap_limit": "512m", "cpus": 1.0, "pids_limit": 2048},
                "db": {"mem_limit": "1073741824", "memswap_limit": "1073741824", "cpus": 0.5, "pids_limit": 100},
                "job": {"cpus": 1.0, "pids_limit": 2048}}));
        }
        let mut model = given.clone();
        hold_caps(CapsLevel::Watched, &mut model, 1.0);
        assert_eq!(model, given, "the engine would refuse a capped container");
    }
}
