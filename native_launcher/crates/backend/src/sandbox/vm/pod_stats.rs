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
/// sets up or starts anything.
pub fn machine_ready() -> bool {
    engine::started().is_some_and(|e| e.machine_state() == MachineState::Ready)
}

/// The one `podman stats` call; None when the engine was never made or the call failed.
/// Callers check [`machine_ready`] first.
pub fn read() -> Option<String> {
    let e = engine::started()?;
    let cmd = engine::podman(e.os(), &Paths::this_ducky(), e.machine()).command(&ARGS);
    engine::run_limited(cmd, LIMIT).ok().filter(|ran| ran.ok).map(|ran| ran.stdout)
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
        // Native Podman: no VM.
        Os::Linux => (&[], ""),
    }
}
