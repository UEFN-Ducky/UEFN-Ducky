//! Hold the containers' total on Linux with one slice of Ducky's own (S6.16).
//!
//! Linux has no VM to cap: Ducky's containers run as the person, beside their own. Where
//! the user's systemd may hand `memory` and `cpu` to user services (S1.11), every Ducky
//! container runs under `ducky.slice` and that slice holds the budget. Only that slice is
//! ever named, never `user.slice` or another of the person's (that would cap their desktop).
//! `kube play` has no `--cgroup-parent` (S1.11): its pods stay out, under the watchdog (S8.31).
//! Without a slice `caps_level()` is `each` (S6.14): each container keeps its own cap.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::process::Command;
use std::sync::OnceLock;

use serde_json::Value;

use super::budget::SLICE;
use super::contracts::Budget;
use super::rootless::{parse_systemd_version, HostFacts};

/// Does this PC pass S1.11's test: cgroup v2, a user systemd, and `memory` and `cpu` among
/// the controllers its user service may hand on?
pub fn delegates(f: &HostFacts) -> bool {
    let ctl = f.user_controllers.as_deref().unwrap_or("");
    let has = |c: &str| ctl.split_whitespace().any(|w| w == c);
    f.cgroup_v2 && f.systemd.is_some() && has("memory") && has("cpu")
}

/// `ducky.slice` for a PC that delegates, else `None`.
pub fn slice_for(f: &HostFacts) -> Option<&'static str> {
    delegates(f).then_some(SLICE)
}

/// This PC's slice, probed once at Ducky's first Podman use.
pub fn linux_slice() -> Option<&'static str> {
    static SLICE_HERE: OnceLock<Option<&'static str>> = OnceLock::new();
    *SLICE_HERE.get_or_init(|| slice_for(&probe()))
}

fn probe() -> HostFacts {
    let out = |p: &str, a: &[&str]| {
        Command::new(p).args(a).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let uid = out("id", &["-u"]).map(|u| u.trim().to_string());
    HostFacts {
        cgroup_v2: out("podman", &["info", "--format", "{{.Host.CgroupsVersion}}"]).is_some_and(|v| v.trim() == "v2"),
        systemd: out("systemctl", &["--version"]).as_deref().and_then(parse_systemd_version),
        // Only a running user systemd has this file, so it also answers "a user systemd".
        user_controllers: uid.and_then(|u| {
            std::fs::read_to_string(format!("/sys/fs/cgroup/user.slice/user-{u}.slice/user@{u}.service/cgroup.controllers")).ok()
        }),
        ..HostFacts::default()
    }
}

/// A Podman argv (subcommand first) with `--cgroup-parent` added for `run`, `create`,
/// `build` and `pod create`; anything else (`kube play` included) is returned as is.
pub fn podman_args(slice: Option<&str>, args: &[String]) -> Vec<String> {
    let mut out = args.to_vec();
    let Some(slice) = slice else { return out };
    let at = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["run" | "create" | "build", ..] => 1,
        ["pod", "create", ..] => 2,
        _ => return out,
    };
    out.insert(at, format!("--cgroup-parent={slice}"));
    out
}

/// `check_compose` with a slice: each service of the checked model runs under it. A compose
/// file's own `cgroup_parent` never gets here (S7.4 refuses it).
pub fn compose_into_slice(slice: Option<&str>, model: &mut Value) {
    let (Some(slice), Some(services)) = (slice, model.get_mut("services").and_then(Value::as_object_mut)) else {
        return;
    };
    for svc in services.values_mut().filter_map(Value::as_object_mut) {
        svc.insert("cgroup_parent".into(), slice.into());
    }
}

/// `apply_budget()` on Linux: the user's systemd caps Ducky's slice, and only it.
pub fn apply_budget_argv(b: Budget) -> Vec<String> {
    vec![
        "systemctl".into(),
        "--user".into(),
        "set-property".into(),
        SLICE.into(),
        format!("MemoryMax={}M", b.memory_mb),
        format!("CPUQuota={}%", b.cpus * 100),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::caps::{caps_level, CapsFacts, CapsLevel, Host};
    use super::*;
    use serde_json::json;

    fn delegating() -> HostFacts {
        HostFacts {
            cgroup_v2: true,
            systemd: Some(255),
            user_controllers: Some("cpuset cpu io memory pids\n".into()),
            ..HostFacts::default()
        }
    }

    fn argv(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn a_linux_pc_with_delegation_gets_the_slice() {
        assert_eq!(slice_for(&delegating()), Some("ducky.slice"));
        let no_cpu = HostFacts { user_controllers: Some("memory pids".into()), ..delegating() };
        let v1 = HostFacts { cgroup_v2: false, ..delegating() };
        let no_systemd = HostFacts { systemd: None, ..delegating() };
        let no_file = HostFacts { user_controllers: None, ..delegating() };
        for f in [no_cpu, v1, no_systemd, no_file] {
            assert_eq!(slice_for(&f), None, "{f:?}");
        }
    }

    #[test]
    fn each_podman_call_names_the_slice() {
        let s = Some("ducky.slice");
        assert_eq!(podman_args(s, &argv("run -d img")), argv("run --cgroup-parent=ducky.slice -d img"));
        assert_eq!(podman_args(s, &argv("create img")), argv("create --cgroup-parent=ducky.slice img"));
        assert_eq!(podman_args(s, &argv("build -t x .")), argv("build --cgroup-parent=ducky.slice -t x ."));
        assert_eq!(podman_args(s, &argv("pod create --name p")), argv("pod create --cgroup-parent=ducky.slice --name p"));
        assert_eq!(podman_args(s, &argv("ps -a")), argv("ps -a"));
        assert_eq!(podman_args(None, &argv("run img")), argv("run img"));
    }

    #[test]
    fn the_checked_compose_model_names_the_slice() {
        let mut m = json!({ "services": { "web": { "image": "nginx" }, "db": { "image": "pg" } } });
        compose_into_slice(Some("ducky.slice"), &mut m);
        assert_eq!(m["services"]["web"]["cgroup_parent"], "ducky.slice");
        assert_eq!(m["services"]["db"]["cgroup_parent"], "ducky.slice");
        let before = json!({ "services": { "web": {} } });
        let mut m = before.clone();
        compose_into_slice(None, &mut m);
        assert_eq!(m, before);
    }

    #[test]
    fn kube_play_pods_stay_out_of_the_slice() {
        let a = argv("kube play pod.yaml");
        assert_eq!(podman_args(Some("ducky.slice"), &a), a);
    }

    #[test]
    fn without_delegation_the_level_is_each() {
        let f = HostFacts { user_controllers: Some("memory pids".into()), ..delegating() };
        let facts = CapsFacts {
            host: Host::Linux,
            cgroup_v2: true,
            slice_took_memory_max: slice_for(&f).is_some(),
            cgroupfs: Some(false),
            rootless: Some(true),
        };
        assert_eq!(caps_level(facts), CapsLevel::Each);
        let facts = CapsFacts { slice_took_memory_max: slice_for(&delegating()).is_some(), ..facts };
        assert_eq!(caps_level(facts), CapsLevel::Total);
    }

    #[test]
    fn the_budget_is_set_on_duckys_slice_only() {
        let a = apply_budget_argv(Budget { memory_mb: 4096, cpus: 2 });
        assert_eq!(a, argv("systemctl --user set-property ducky.slice MemoryMax=4096M CPUQuota=200%"));
        assert!(!a.iter().any(|w| w.contains("user.slice") || w.starts_with("user-")));
    }
}
