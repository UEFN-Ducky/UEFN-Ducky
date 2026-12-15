//! Who holds each memory limit on this PC: the OS or Ducky's watchdog (S6.14).
//!
//! There is no level without limits. `Total`: the OS holds each container's cap and the
//! total (S6.13; on Linux the slice, S6.16). `Each`: the OS holds each cap, the watchdog
//! (S8.31) holds the total. `Watched`: the OS holds nothing, so `--memory` stays off (Podman
//! would only warn) and the watchdog holds each cap and the total every [`WATCH_EVERY`].
//! Nothing here changes the person's WSL or systemd settings to raise a level.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

/// How often the watchdog checks what the OS doesn't hold.
pub const WATCH_EVERY: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapsLevel {
    Total,
    Each,
    Watched,
}

impl CapsLevel {
    /// The `caps` value in `vm.state`.
    pub fn as_str(self) -> &'static str {
        match self {
            CapsLevel::Total => "total",
            CapsLevel::Each => "each",
            CapsLevel::Watched => "watched",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Host {
    /// WSL: the VM's own memory holds the total once cgroups v2 hold each cap.
    Windows,
    /// Rootless Podman in a systemd user slice (S6.16).
    Linux,
    /// Lima: same as Windows, the VM holds the total.
    Mac,
}

/// What S1.10 / S1.11 found on this PC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapsFacts {
    pub host: Host,
    /// `podman info` reports cgroups v2 (v1 rootless can't hold per-container caps).
    pub cgroup_v2: bool,
    /// Linux: the Ducky slice took `MemoryMax`. Ignored elsewhere (the VM holds the total).
    pub slice_took_memory_max: bool,
    /// `host.cgroupManager` is `cgroupfs`; `None` when the probe couldn't tell.
    pub cgroupfs: Option<bool>,
    /// `host.security.rootless`; `None` when the probe couldn't tell.
    pub rootless: Option<bool>,
}

impl CapsFacts {
    /// From `podman info --format json`; fields it lacks stay unknown (and so `Watched`).
    pub fn from_podman_info(host: Host, podman_info_json: &str, slice_took_memory_max: bool) -> Self {
        let info: Value = serde_json::from_str(podman_info_json).unwrap_or_default();
        let h = &info["host"];
        CapsFacts {
            host,
            cgroup_v2: h["cgroupVersion"] == "v2",
            slice_took_memory_max,
            cgroupfs: h["cgroupManager"].as_str().map(|m| m == "cgroupfs"),
            rootless: h["security"]["rootless"].as_bool(),
        }
    }
}

/// The level these facts allow.
pub fn caps_level(f: CapsFacts) -> CapsLevel {
    // S1.10: rootless under cgroupfs, crun refuses any limit (exit 126), so the OS holds nothing.
    let (Some(cgroupfs), Some(rootless)) = (f.cgroupfs, f.rootless) else {
        return CapsLevel::Watched;
    };
    if !f.cgroup_v2 || (rootless && cgroupfs) {
        return CapsLevel::Watched;
    }
    match f.host {
        // The VM's own memory holds the total.
        Host::Windows | Host::Mac => CapsLevel::Total,
        Host::Linux if f.slice_took_memory_max => CapsLevel::Total,
        Host::Linux => CapsLevel::Each,
    }
}

/// One sentence with its fix for any level below `Total`; `None` at `Total`.
pub fn caps_why(level: CapsLevel, host: Host) -> Option<&'static str> {
    if level == CapsLevel::Total {
        return None;
    }
    Some(match host {
        Host::Windows => {
            "This PC's Linux VM can't hold a cap per container, so Ducky watches and stops what passes its cap."
        }
        Host::Linux => "This PC's systemd doesn't let user programs cap memory, so Ducky checks every 15 s instead.",
        Host::Mac => "The Ducky VM can hold these limits itself after a Ducky VM update.",
    })
}

/// `caps` and `caps_why` for `vm.state`.
pub fn state_fields(level: CapsLevel, host: Host) -> Value {
    let mut v = serde_json::json!({ "caps": level.as_str() });
    if let Some(why) = caps_why(level, host) {
        v["caps_why"] = why.into();
    }
    v
}

/// Decided once per machine start: `boot` is the VM's boot id (on Linux, a constant per
/// Ducky start), so a restarted machine is probed again and nothing else is.
#[derive(Default)]
pub struct CapsCache(Mutex<Option<(String, CapsLevel)>>);

impl CapsCache {
    pub fn get_or_decide(&self, boot: &str, probe: impl FnOnce() -> CapsFacts) -> CapsLevel {
        let mut slot = self.0.lock().unwrap();
        match &*slot {
            Some((b, level)) if b == boot => *level,
            _ => {
                let level = caps_level(probe());
                *slot = Some((boot.to_string(), level));
                level
            }
        }
    }
}

/// The `--memory` flag for a container with `cap_mb`; left off when the OS holds nothing.
pub fn memory_flag(level: CapsLevel, cap_mb: u64) -> Option<String> {
    (level != CapsLevel::Watched).then(|| format!("--memory={cap_mb}m"))
}

/// `--memory`, `--cpus` and `--pids-limit` for one container; none at `Watched` (crun would
/// refuse the start). Never read a cap back from `inspect`: it shows numbers that don't hold.
pub fn limit_flags(level: CapsLevel, memory_mb: u64, cpus: f64, pids: u32) -> Vec<String> {
    if level == CapsLevel::Watched {
        return Vec::new();
    }
    vec![format!("--memory={memory_mb}m"), format!("--memory-swap={memory_mb}m"), format!("--cpus={cpus}"), format!("--pids-limit={pids}")]
}

/// A checked compose model at `Watched`: takes `mem_limit`, `cpus`, `pids_limit` and
/// `deploy.resources` out of each service and returns them as `{service: {key: value}}`,
/// so the watchdog (S8.31) holds those numbers instead.
pub fn strip_limits(model: &mut Value) -> Value {
    let mut taken = serde_json::Map::new();
    let Some(services) = model.get_mut("services").and_then(Value::as_object_mut) else {
        return Value::Object(taken);
    };
    for (name, svc) in services.iter_mut() {
        let Some(svc) = svc.as_object_mut() else { continue };
        let mut got = serde_json::Map::new();
        for key in ["mem_limit", "cpus", "pids_limit"] {
            if let Some(v) = svc.remove(key) {
                got.insert(key.into(), v);
            }
        }
        if let Some(res) = svc.get_mut("deploy").and_then(Value::as_object_mut).and_then(|d| d.remove("resources")) {
            got.insert("deploy.resources".into(), res);
        }
        if !got.is_empty() {
            taken.insert(name.clone(), Value::Object(got));
        }
    }
    Value::Object(taken)
}

/// What the watchdog must hold at this level: (each container's cap, the total).
pub fn watchdog_holds(level: CapsLevel) -> (bool, bool) {
    match level {
        CapsLevel::Total => (false, false),
        CapsLevel::Each => (false, true),
        CapsLevel::Watched => (true, true),
    }
}

/// `stack_up` at `Each`: every service of the checked compose model without a memory limit
/// gets `mem_limit` = `cap_mb` (S6.12's cap). Returns the services it filled.
pub fn fill_mem_limits(level: CapsLevel, model: &mut Value, cap_mb: u64) -> Vec<String> {
    if level != CapsLevel::Each {
        return Vec::new();
    }
    let Some(services) = model.get_mut("services").and_then(Value::as_object_mut) else {
        return Vec::new();
    };
    let mut filled = Vec::new();
    for (name, svc) in services.iter_mut() {
        let has = svc.get("mem_limit").is_some_and(|v| !v.is_null())
            || svc.pointer("/deploy/resources/limits/memory").is_some_and(|v| !v.is_null());
        if let (false, Some(obj)) = (has, svc.as_object_mut()) {
            obj.insert("mem_limit".into(), format!("{cap_mb}m").into());
            filled.push(name.clone());
        }
    }
    filled
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Facts from a systemd-managed (or rootful) machine.
    fn facts(host: Host, cgroup_v2: bool, slice: bool) -> CapsFacts {
        CapsFacts { host, cgroup_v2, slice_took_memory_max: slice, cgroupfs: Some(false), rootless: Some(true) }
    }

    #[test]
    fn a_rootless_cgroupfs_machine_is_watched() {
        let info = r#"{"host":{"cgroupVersion":"v2","cgroupManager":"cgroupfs","security":{"rootless":true}}}"#;
        for host in [Host::Windows, Host::Linux, Host::Mac] {
            assert_eq!(caps_level(CapsFacts::from_podman_info(host, info, true)), CapsLevel::Watched);
        }
        let rootful = info.replace("true", "false");
        assert_eq!(caps_level(CapsFacts::from_podman_info(Host::Windows, &rootful, false)), CapsLevel::Total);
        let systemd = info.replace("cgroupfs", "systemd");
        assert_eq!(caps_level(CapsFacts::from_podman_info(Host::Windows, &systemd, false)), CapsLevel::Total);
        assert!(caps_why(CapsLevel::Watched, Host::Windows).unwrap().contains("watches and stops"));
    }

    #[test]
    fn an_unknown_probe_is_watched() {
        for info in ["", "not json", r#"{"host":{"cgroupVersion":"v2"}}"#] {
            assert_eq!(caps_level(CapsFacts::from_podman_info(Host::Windows, info, false)), CapsLevel::Watched);
        }
        let f = CapsFacts { rootless: None, ..facts(Host::Linux, true, true) };
        assert_eq!(caps_level(f), CapsLevel::Watched);
    }

    #[test]
    fn no_limit_flag_at_watched() {
        assert!(limit_flags(CapsLevel::Watched, 512, 1.0, 256).is_empty());
        assert_eq!(limit_flags(CapsLevel::Each, 512, 0.5, 256), vec!["--memory=512m", "--memory-swap=512m", "--cpus=0.5", "--pids-limit=256"]);
    }

    #[test]
    fn strip_limits_returns_what_it_took() {
        let mut m = json!({ "services": {
            "web": { "image": "nginx", "mem_limit": "1g", "cpus": 0.5, "pids_limit": 100 },
            "api": { "image": "api", "deploy": { "replicas": 1, "resources": { "limits": { "memory": "256m" } } } },
            "db": { "image": "pg" },
        }});
        let taken = strip_limits(&mut m);
        assert_eq!(taken, json!({
            "web": { "mem_limit": "1g", "cpus": 0.5, "pids_limit": 100 },
            "api": { "deploy.resources": { "limits": { "memory": "256m" } } },
        }));
        assert_eq!(m["services"]["web"], json!({ "image": "nginx" }));
        assert_eq!(m["services"]["api"], json!({ "image": "api", "deploy": { "replicas": 1 } }));
        assert_eq!(m["services"]["db"], json!({ "image": "pg" }));
    }

    #[test]
    fn cgroups_v1_rootless_is_watched() {
        for host in [Host::Windows, Host::Linux, Host::Mac] {
            assert_eq!(caps_level(facts(host, false, true)), CapsLevel::Watched);
        }
        assert_eq!(watchdog_holds(CapsLevel::Watched), (true, true));
        assert_eq!(WATCH_EVERY, Duration::from_secs(15));
    }

    #[test]
    fn a_slice_that_takes_the_cap_is_total() {
        assert_eq!(caps_level(facts(Host::Linux, true, true)), CapsLevel::Total);
        assert_eq!(caps_level(facts(Host::Linux, true, false)), CapsLevel::Each);
        assert_eq!(caps_level(facts(Host::Windows, true, false)), CapsLevel::Total);
        assert_eq!(watchdog_holds(CapsLevel::Total), (false, false));
        assert_eq!(watchdog_holds(CapsLevel::Each), (false, true));
    }

    #[test]
    fn each_writes_a_cap_into_services_without_one() {
        let mut model = json!({ "services": {
            "web": { "image": "nginx" },
            "db": { "image": "pg", "mem_limit": "1g" },
            "api": { "image": "api", "deploy": { "resources": { "limits": { "memory": "256m" } } } },
        }});
        assert_eq!(fill_mem_limits(CapsLevel::Each, &mut model, 512), vec!["web".to_string()]);
        assert_eq!(model["services"]["web"]["mem_limit"], "512m");
        assert_eq!(model["services"]["db"]["mem_limit"], "1g");
        assert!(model["services"]["api"].get("mem_limit").is_none());
        let before = json!({ "services": { "web": {} } });
        for level in [CapsLevel::Total, CapsLevel::Watched] {
            let mut m = before.clone();
            assert!(fill_mem_limits(level, &mut m, 512).is_empty());
            assert_eq!(m, before);
        }
    }

    #[test]
    fn watched_leaves_the_flag_off() {
        assert_eq!(memory_flag(CapsLevel::Watched, 512), None);
        assert_eq!(memory_flag(CapsLevel::Each, 512).as_deref(), Some("--memory=512m"));
        assert_eq!(memory_flag(CapsLevel::Total, 512).as_deref(), Some("--memory=512m"));
    }

    #[test]
    fn a_lower_level_says_why_with_its_fix() {
        assert_eq!(state_fields(CapsLevel::Total, Host::Linux), json!({ "caps": "total" }));
        let w = state_fields(CapsLevel::Watched, Host::Windows);
        assert_eq!(w["caps"], "watched");
        assert!(w["caps_why"].as_str().unwrap().contains("Linux VM"));
        let l = state_fields(CapsLevel::Each, Host::Linux);
        assert_eq!(l["caps"], "each");
        assert!(l["caps_why"].as_str().unwrap().contains("every 15 s"));
    }

    #[test]
    fn decided_once_per_machine_start() {
        let cache = CapsCache::default();
        let mut probes = 0;
        let mut probe = |v2| {
            probes += 1;
            facts(Host::Windows, v2, false)
        };
        assert_eq!(cache.get_or_decide("boot-1", || probe(true)), CapsLevel::Total);
        assert_eq!(cache.get_or_decide("boot-1", || probe(false)), CapsLevel::Total);
        assert_eq!(cache.get_or_decide("boot-2", || probe(false)), CapsLevel::Watched);
        assert_eq!(probes, 2);
    }
}
