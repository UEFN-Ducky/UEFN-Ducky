//! The tab's calls for builds, stacks, the cluster, the network, usage, notices, templates, keys,
//! languages, developer tools, health, reset, VM snapshots and clock jobs.
//!
//! Each arm hands the call to its feature's `tab`. Three of them can open a way in from outside
//! Ducky ([`DOORS`]): opening it answers 'off' until the person's switch in the settings is on.
//! A remote caller never gets here (`panel::call_in` refuses it first).

use std::sync::Arc;

use serde_json::{json, Value};

use super::Fields;
use crate::api::Api;
use crate::sandbox::panel::{refusal, unsupported};
use crate::sandbox::runtimes::shelf;
use crate::sandbox::stack_check::scale;
use crate::sandbox::vm::{networks, snapshot};
use crate::sandbox::{
    bake, build_checks, build_insight, certs, cluster_options, compose_kube, devcontainer, engine_door, env_store, events, extra_folders, health_watch, init_project, key_gate, kit, mirrors, net_log, notices,
    proxy, publish, reset, run_files, ssh_door, stack_jobs, stats_tool, templates,
};

/// The panel methods [`answer`] serves.
pub const SERVED: &[&str] = &[
    "sandbox_build_insight",
    "sandbox_build_check",
    "sandbox_bake",
    "sandbox_stack_job",
    // A stack's clock jobs: list, the yes for this content, run now.
    "sandbox_stack_jobs",
    "sandbox_stack_scale",
    "sandbox_init_project",
    "sandbox_compose_kube",
    "sandbox_cluster_options",
    "sandbox_cluster_forward",
    "sandbox_kubeconfig",
    "sandbox_network_edit",
    "sandbox_proxy",
    "sandbox_certs",
    "sandbox_mirrors",
    "sandbox_open_port",
    "sandbox_usage",
    "sandbox_notices",
    "sandbox_diagnostics_save",
    "sandbox_templates",
    "sandbox_kit",
    "sandbox_snapshots",
    "sandbox_keys",
    "sandbox_connections",
    "sandbox_extra_folders",
    "sandbox_env",
    "sandbox_run_files",
    "sandbox_runtimes",
    "sandbox_devcontainer",
    "sandbox_engine_door",
    "sandbox_ssh_door",
    "sandbox_health",
    "sandbox_reset",
];

/// A way in from outside Ducky, off until the person turns it on.
struct Door {
    method: &'static str,
    /// Its switch in the settings; missing, or anything but `true`, is off.
    setting: &'static str,
    /// The actions held back while it is off; what only looks or closes is never held back.
    /// None = the whole method is the door: everything but a look and its own switch.
    opens: Option<&'static [&'static str]>,
    off: &'static str,
}

static DOORS: [Door; 3] = [
    // A port on this PC alone (`open`) is no door.
    Door { method: "sandbox_open_port", setting: "sandbox_home_ports", opens: Some(&["lan_open"]), off: "off: turn on home network ports under Settings, Network" },
    Door { method: "sandbox_kubeconfig", setting: "sandbox_own_kubectl", opens: Some(&["copy", "add"]), off: "off: turn on your own kubectl under Settings" },
    Door { method: "sandbox_engine_door", setting: "sandbox_engine_door", opens: None, off: "off: turn it on under Developer tools" },
];

/// The answer of a door that is off; None = let the call through.
fn shut(name: &str, action: &str, setting: impl Fn(&str) -> Value) -> Option<Value> {
    let door = DOORS.iter().find(|door| door.method == name)?;
    if setting(door.setting) == json!(true) {
        return None;
    }
    match (door.opens, action) {
        (Some(held), _) if !held.contains(&action) => return None,
        (None, "on" | "off") => return None,
        // A look isn't a mistake: the card draws its switch from this.
        (None, "" | "status") => return Some(json!({"ok": true, "on": false, "note": door.off})),
        _ => {}
    }
    Some(refusal("forbidden", door.off.into(), Some("Only the person can turn this on; nothing was opened.")))
}

pub async fn answer(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if DOORS.iter().any(|door| door.method == name) {
        // Settings that can't be read open nothing.
        let saved = crate::api::settings::load(&api).await.ok();
        let action = args.get("action").and_then(Value::as_str).unwrap_or_default().trim();
        if let Some(off) = shut(name, action, |key| saved.as_ref().map_or(Value::Null, |s| s.get(key).clone())) {
            return off;
        }
    }
    match name {
        "sandbox_build_insight" => build_insight::tab(api, name, args).await,
        "sandbox_build_check" => build_checks::tab(api, name, args).await,
        "sandbox_bake" => bake::tab(api, name, args).await,
        "sandbox_stack_job" | "sandbox_stack_jobs" => stack_jobs::tab(api, name, args).await,
        "sandbox_stack_scale" => scale::tab(api, name, args).await,
        "sandbox_init_project" => init_project::tab(api, name, args).await,
        "sandbox_compose_kube" => compose_kube::tab(api, name, args).await,
        "sandbox_cluster_options" | "sandbox_cluster_forward" | "sandbox_kubeconfig" => cluster_options::tab(api, name, args).await,
        "sandbox_network_edit" => networks::tab(api, name, args).await,
        "sandbox_proxy" => proxy::tab(api, name, args).await,
        "sandbox_certs" => certs::tab(api, name, args).await,
        "sandbox_mirrors" => mirrors::tab(api, name, args).await,
        "sandbox_open_port" => publish::tab(api, name, args).await,
        "sandbox_usage" => stats_tool::tab(api, name, args).await,
        "sandbox_notices" => notices::tab(api, name, args).await,
        // With no parts it only lists them; the place to save is asked in Ducky's own window.
        "sandbox_diagnostics_save" => events::tab(api, name, args).await,
        "sandbox_templates" => templates::tab(api, name, args).await,
        "sandbox_kit" => kit::tab(api, name, args).await,
        "sandbox_snapshots" => snapshot::tab(api, name, args).await,
        "sandbox_keys" => key_gate::tab(api, name, args).await,
        "sandbox_connections" => net_log::tab(api, name, args).await,
        "sandbox_extra_folders" => extra_folders::tab(api, name, args).await,
        "sandbox_env" => env_store::tab(api, name, args).await,
        "sandbox_run_files" => run_files::tab(api, name, args).await,
        "sandbox_runtimes" => shelf::tab(api, name, args).await,
        "sandbox_devcontainer" => devcontainer::tab(api, name, args).await,
        "sandbox_engine_door" => engine_door::tab(api, name, args).await,
        "sandbox_ssh_door" => ssh_door::tab(api, name, args).await,
        "sandbox_health" => health_watch::tab(api, name, args).await,
        "sandbox_reset" => reset::tab(api, name, args).await,
        _ => unsupported(name),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::api::Reach;
    use crate::sandbox::panel::{self, Caller};
    use crate::sandbox::tab::more_a;

    fn api() -> Arc<Api> {
        let base = std::env::temp_dir().join(format!("ducky-tab-more-b-{}", crate::api::uuid4()));
        Api::new(Arc::new(crate::store::http::Repos::new(base)), HashMap::new())
    }

    /// Arguments that name nothing that exists and no action a feature knows.
    fn nothing() -> Fields {
        let args = json!({"action": "nope", "job_id": "none", "request": {}, "project": "none", "service": "web", "command": [], "row_id": "none"});
        args.as_object().unwrap().clone()
    }

    #[test]
    fn every_new_method_is_served() {
        let names: Vec<&str> = panel::names().collect();
        let at = |name: &str| names.iter().position(|n| *n == name).unwrap_or_else(|| panic!("{name} is not in the catalog"));
        for name in &names[at("sandbox_all_logs")..=at("sandbox_reset")] {
            let places = [more_a::SERVED, SERVED].iter().filter(|list| list.contains(name)).count();
            assert_eq!(places, 1, "{name}: in exactly one of more_a and more_b");
        }
        for name in more_a::SERVED.iter().chain(SERVED) {
            assert!(names.contains(name), "{name} is not in the catalog");
        }
    }

    #[tokio::test]
    async fn one_call_per_method_answers_with_a_reason() {
        for name in SERVED {
            let out = answer(api(), name, nothing()).await;
            assert!(out["ok"].is_boolean(), "{name}: {out}");
            if out["ok"] == false {
                assert!(out["code"].is_string() && out["error"].as_str().is_some_and(|e| !e.trim().is_empty()), "{name}: {out}");
            }
        }
    }

    /// What a door holds back while it is off.
    fn held(door: &Door) -> &'static [&'static str] {
        door.opens.unwrap_or(&["open", "keep"])
    }

    #[tokio::test]
    async fn each_switch_is_off_by_default() {
        for door in &DOORS {
            assert!(SERVED.contains(&door.method), "{}", door.method);
            for action in held(door) {
                let mut args = nothing();
                args.insert("action".into(), json!(action));
                let out = answer(api(), door.method, args).await;
                assert_eq!((out["code"].clone(), out["error"].clone()), (json!("forbidden"), json!(door.off)), "{} {action}", door.method);
            }
        }
        let out = answer(api(), "sandbox_engine_door", Fields::from_iter([("action".to_string(), json!("status"))])).await;
        assert_eq!((out["on"].clone(), out["note"].clone()), (json!(false), json!("off: turn it on under Developer tools")));
    }

    #[test]
    fn only_a_true_switch_opens_and_the_rest_always_works() {
        for door in &DOORS {
            for action in held(door) {
                for off in [Value::Null, json!(false), json!(1), json!("true"), json!({}), json!([])] {
                    assert!(shut(door.method, action, |_| off.clone()).is_some(), "{} {action}: {off}", door.method);
                }
                assert!(shut(door.method, action, |key| json!(key == door.setting)).is_none(), "{} reads its own switch", door.method);
                assert!(shut(door.method, action, |key| json!(key != door.setting)).is_some(), "{} reads no other switch", door.method);
            }
        }
        for (method, action) in [
            ("sandbox_open_port", "list"),
            ("sandbox_open_port", "open"),
            ("sandbox_open_port", "lan_close"),
            ("sandbox_kubeconfig", "status"),
            ("sandbox_kubeconfig", "remove"),
            ("sandbox_engine_door", "on"),
            ("sandbox_engine_door", "off"),
        ] {
            assert!(shut(method, action, |_| Value::Null).is_none(), "{method} {action} is not held back");
        }
        assert!(shut("sandbox_health", "open", |_| Value::Null).is_none(), "no door, no switch");
    }

    #[tokio::test]
    async fn a_remote_caller_is_refused_for_each() {
        let methods = panel::methods();
        for name in SERVED {
            assert!(methods[name].reach == Reach::ThisPc, "{name}");
            let out = panel::call(api(), name, nothing(), Caller::Remote).await;
            assert_eq!(out["code"], "forbidden", "{name}: {out}");
        }
    }

    #[test]
    fn an_agent_has_no_snapshot_call() {
        assert!(!include_str!("../../mcp/catalog.rs").contains("\"sandbox_snapshot"), "no agent tool saves or restores the VM");
        assert!(!include_str!("../vm/snapshot.rs").contains("fn agent("), "a snapshot is the person's alone");
    }
}
