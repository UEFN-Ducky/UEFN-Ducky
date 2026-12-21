//! One `podman stats` for every container at once (S8.24), in S1.10's plain-number format
//! (`{{json .}}`: `CPUNano`, `MemUsage`, `MemLimit`, `PIDs` as numbers, not `"53.14MB"`).
//!
//! A call takes 5 to 13 s on Windows (S1.10), so the meter asks once for all containers and
//! caches the answer; never once per row. Under cgroupfs the numbers are the whole session
//! scope's, not one container's (S1.10 §3): right per row only once containers get their own
//! cgroup.

use std::time::Duration;

use serde::Deserialize;

use super::engine::{self, MachineState, Os, Paths};

pub const ARGS: [&str; 4] = ["stats", "--no-stream", "--format", "{{json .}}"];
const LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Sample {
    #[serde(rename = "Name", default)]
    pub name: String,
    #[serde(rename = "ContainerID", default)]
    pub id: String,
    /// CPU time so far, nanoseconds.
    #[serde(rename = "CPUNano", default)]
    pub cpu_nano: u64,
    /// Bytes in use.
    #[serde(rename = "MemUsage", default)]
    pub mem: u64,
    /// Bytes allowed; the guest's total when uncapped.
    #[serde(rename = "MemLimit", default)]
    pub limit: u64,
    #[serde(rename = "PIDs", default)]
    pub pids: u64,
}

/// One JSON object per line, or one array (Podman versions differ). Lines that aren't a
/// sample are skipped.
pub fn parse(text: &str) -> Vec<Sample> {
    let text = text.trim();
    if text.starts_with('[') {
        return serde_json::from_str(text).unwrap_or_default();
    }
    text.lines().filter_map(|line| serde_json::from_str(line.trim()).ok()).collect()
}

/// True only when this run already made the engine and its machine is up. Never makes,
/// sets up or starts anything. A check that read Ready in the last few seconds stands: the
/// look itself is two or three programs (seconds each, far more in a busy VM), and a page that
/// looked again on every load ran past the 30 s its call gets.
pub fn machine_ready() -> bool {
    engine::started().is_some_and(|e| e.ready_lately() || e.machine_state() == MachineState::Ready)
}

/// The one `podman stats` call; None when the engine was never made or the call failed.
/// Callers check [`machine_ready`] first.
pub fn read() -> Option<String> {
    let e = engine::started()?;
    let cmd = engine::podman(e.os(), &Paths::this_ducky(), e.machine()).command(&ARGS);
    engine::run_limited(cmd, LIMIT).ok().filter(|ran| ran.ok).map(|ran| ran.stdout)
}

/// One pod's figures from the kubelet's summary (S8.33).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Pod {
    pub namespace: String,
    pub name: String,
    /// 100 = one full core.
    pub cpu_percent: f64,
    /// Working set.
    pub memory_mb: u64,
}

const POD_LIMIT: Duration = Duration::from_secs(10);

/// A kind cluster's only node.
pub fn node_of(cluster: &str) -> String {
    format!("{cluster}-control-plane")
}

/// `kubectl` arguments for the node's stats summary with that cluster's kubeconfig (S1.10 §8).
pub fn summary_args(node: &str, kubeconfig: &std::path::Path) -> Vec<String> {
    vec![
        "get".into(),
        "--raw".into(),
        format!("/api/v1/nodes/{node}/proxy/stats/summary"),
        "--kubeconfig".into(),
        kubeconfig.to_string_lossy().into_owned(),
    ]
}

/// Each pod's CPU and memory, heaviest first. A summary that isn't JSON gives none.
pub fn parse_summary(text: &str) -> Vec<Pod> {
    let summary: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let mut pods: Vec<Pod> = summary["pods"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| Pod {
            namespace: p["podRef"]["namespace"].as_str().unwrap_or_default().into(),
            name: p["podRef"]["name"].as_str().unwrap_or_default().into(),
            cpu_percent: (p["cpu"]["usageNanoCores"].as_f64().unwrap_or(0.0) / 1e6).round() / 10.0,
            memory_mb: p["memory"]["workingSetBytes"].as_u64().unwrap_or(0) / (1024 * 1024),
        })
        .collect();
    pods.sort_by(|a, b| b.memory_mb.cmp(&a.memory_mb).then_with(|| a.name.cmp(&b.name)));
    pods
}

/// Asked only while a cluster's Stats page is open, or by `sandbox_stats(pods=true)`; 10 s limit.
pub fn pods(kubectl: &std::path::Path, kubeconfig: &std::path::Path, cluster: &str) -> super::VmResult<Vec<Pod>> {
    let mut cmd = std::process::Command::new(kubectl);
    cmd.args(summary_args(&node_of(cluster), kubeconfig));
    let ran = engine::run_limited(cmd, POD_LIMIT)?;
    Ok(if ran.ok { parse_summary(&ran.stdout) } else { Vec::new() })
}

/// The host processes that are Ducky's VM on `os`, and what the label must say about them.
pub fn vm_processes(os: Os) -> (&'static [&'static str], &'static str) {
    match os {
        // One VM for every WSL distro (S1.10 §7): the person's own distros count too.
        Os::Windows => (&["vmmemWSL", "vmmem"], "WSL's VM, shared with your own WSL distros"),
        Os::MacOs => (
            &["qemu-system-aarch64", "qemu-system-x86_64", "vfkit", "krunkit", "limactl"],
            "Ducky's Linux VM",
        ),
        // Lima with QEMU.
        Os::Linux => (&["qemu-system-aarch64", "qemu-system-x86_64", "limactl"], "Ducky's Linux VM"),
    }
}
