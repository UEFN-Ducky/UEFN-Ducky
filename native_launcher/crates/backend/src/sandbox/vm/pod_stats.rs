//! One `podman stats` for every container at once (S8.24), in S1.10's plain-number format
//! (`{{json .}}`: `CPUNano`, `MemUsage`, `MemLimit`, `PIDs` as numbers, not `"53.14MB"`).
//!
//! A call takes 5 to 13 s on Windows (S1.10), so the meter asks once for all containers and
//! caches the answer; never once per row. Under cgroupfs the numbers are the whole session
//! scope's, not one container's (S1.10 §3): right per row only once containers get their own
//! cgroup.

use std::time::Duration;

use serde::Deserialize;

use super::engine::{self, MachineState, Os};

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

/// True only when this run already made an engine and its machine is up, a chat's own one too.
/// Never makes, sets up or starts anything. A check that read Ready in the last few seconds
/// stands: the look itself is two or three programs (seconds each, far more in a busy VM), and a
/// page that looked again on every load ran past the 30 s its call gets.
pub fn machine_ready() -> bool {
    let every = engine::every_started();
    every.iter().any(|(_, e)| e.ready_lately()) || every.iter().any(|(_, e)| e.known_state() == MachineState::Ready)
}

/// A look that may take long, answered within a limit: the look goes on on its own thread and
/// a caller past the limit gets the last look's answer instead (None before any look ended).
/// One look at a time; a caller that finds one in flight waits for it, never starts a second.
pub struct Look<T = bool> {
    last: std::sync::Mutex<Option<T>>,
    busy: std::sync::atomic::AtomicBool,
}

impl<T: Clone + Send + 'static> Look<T> {
    #[allow(clippy::new_without_default)] // const: every Look is a static, which Default can't make
    pub const fn new() -> Self {
        Self { last: std::sync::Mutex::new(None), busy: std::sync::atomic::AtomicBool::new(false) }
    }

    fn last(&self) -> Option<T> {
        self.last.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A look is running (its answer not stored yet).
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> bool {
        self.busy.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[allow(clippy::disallowed_methods)] // the caller's blocking thread (`spawn_blocking`)
    pub fn within(&'static self, limit: Duration, look: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        use std::sync::atomic::Ordering;
        if !self.busy.swap(true, Ordering::SeqCst) {
            let started = std::thread::Builder::new().name("sandbox-vm-look".into()).spawn(move || {
                let answer = look();
                *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(answer);
                self.busy.store(false, Ordering::SeqCst);
            });
            if started.is_err() {
                self.busy.store(false, Ordering::SeqCst);
                return self.last();
            }
        }
        let end = std::time::Instant::now() + limit;
        while self.busy.load(Ordering::SeqCst) && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(25));
        }
        self.last()
    }
}

/// How long a page waits for [`machine_ready_for_page`]'s look.
pub const PAGE_LOOK: Duration = Duration::from_secs(8);

/// [`machine_ready`] for a page's own call, which the backend cuts at 30 s. The look is up to
/// three programs of 60 s each (the OS version, the machine list, the engine's info), and a
/// busy engine answers them slowly: the Volumes page then ran past its 30 s again and again
/// (HTTP 504) though nothing was wrong. Past [`PAGE_LOOK`] the page takes the last look's
/// answer; the look itself goes on and the next load has it. False before any look ended.
pub fn machine_ready_for_page() -> bool {
    static LOOK: Look = Look::new();
    let every = engine::every_started();
    if every.is_empty() {
        return false;
    }
    if every.iter().any(|(_, e)| e.ready_lately()) {
        return true;
    }
    LOOK.within(PAGE_LOOK, move || every.iter().any(|(_, e)| e.known_state() == MachineState::Ready)).unwrap_or(false)
}

#[cfg(test)]
mod look_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A look that is slow until let go: no sleep a stalled PC could outlast.
    fn wait_while(held: &AtomicBool) {
        let began = std::time::Instant::now();
        while held.load(Ordering::SeqCst) {
            assert!(began.elapsed() < Duration::from_secs(30), "nobody let the look go in 30 s");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_slow_look_answers_within_the_limit_with_the_last_looks_answer() {
        static LOOK: Look = Look::new();
        static HELD: AtomicBool = AtomicBool::new(true);
        let fast = Duration::from_millis(40);
        assert_eq!(LOOK.within(Duration::from_secs(60), || true), Some(true), "a look inside the limit is the answer");
        let slow = || {
            wait_while(&HELD);
            false
        };
        // It came back while the look is still held: the limit ended the wait, not the look.
        assert_eq!(LOOK.within(fast, slow), Some(true), "past the limit: the last look's answer");
        // The slow look is still in flight: this caller waits for it and starts no second one.
        let let_go = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            HELD.store(false, Ordering::SeqCst);
        });
        assert_eq!(LOOK.within(Duration::from_secs(60), || panic!("a second look started")), Some(false));
        let_go.join().unwrap();
    }

    #[test]
    fn before_any_look_ended_there_is_no_answer() {
        static LOOK: Look = Look::new();
        static HELD: AtomicBool = AtomicBool::new(true);
        let slow = || {
            wait_while(&HELD);
            true
        };
        assert_eq!(LOOK.within(Duration::from_millis(20), slow), None);
        HELD.store(false, Ordering::SeqCst);
    }
}

/// The one `podman stats` call in each machine that is up; None when none is or every call failed.
/// Callers check [`machine_ready`] first. A read that worked also looks at the shared machine's
/// memory now and then ([`look_at_memory`]), so the budgets are held under what it has.
pub fn read() -> Option<String> {
    let asked = |cmd| engine::run_limited(cmd, LIMIT).ok().filter(|ran| ran.ok).map(|ran| ran.stdout);
    let up: Vec<_> = super::every_vm().into_iter().filter(|(_, vm)| vm.engine().ready_lately() || vm.engine().known_state() == MachineState::Ready).collect();
    // A cluster's nodes run in a machine of their own, which only its own Podman can count.
    let nodes = super::cluster::MACHINE.podman_command(&ARGS);
    let answers = std::thread::scope(|all| {
        let looks: Vec<_> = up.iter().map(|(_, vm)| vm.podman().command(&ARGS)).chain(nodes).map(|cmd| all.spawn(move || asked(cmd))).collect();
        looks.into_iter().map(|look| look.join().ok().flatten()).collect::<Vec<_>>()
    });
    let (machines, nodes) = answers.split_at(up.len());
    let first = machines.iter().flatten().next()?.clone();
    let out = machines.iter().flatten().skip(1).chain(nodes.iter().flatten()).fold(first, |out, more| with_nodes(out, Some(more.as_str())));
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    // The budgets are the shared machine's: its size is what the person set.
    if let Some((_, vm)) = up.iter().find(|(machine, _)| *machine == super::Machine::Shared) {
        look_at_memory(&LAST, std::time::Instant::now(), || asked(vm.podman().command(&MEM_TOTAL_ARGS)), crate::sandbox::resource_control::set_vm_memory);
    }
    Some(out)
}

/// Two machines' samples as one text, a sample a line. An answer that is one array (Podman
/// versions differ) can't take a line more.
fn with_nodes(mut out: String, nodes: Option<&str>) -> String {
    if let Some(nodes) = nodes.filter(|_| !out.trim_start().starts_with('[')) {
        out.truncate(out.trim_end().len());
        out.push('\n');
        out.push_str(nodes);
    }
    out
}

/// The Linux machine's total memory in bytes, as its own Podman reports it.
pub const MEM_TOTAL_ARGS: [&str; 3] = ["info", "--format", "{{.Host.MemTotal}}"];
/// The machine's memory only changes when it is resized and started again.
pub const MEMORY_EVERY: Duration = Duration::from_secs(600);

/// MB from `podman info --format {{.Host.MemTotal}}` (bytes). None for anything else, and
/// for 0: an unreadable answer must never read as a machine with no memory.
pub fn parse_mem_total(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok().map(|bytes| bytes / (1024 * 1024)).filter(|mb| *mb > 0)
}

/// After a stats read that worked: at most every [`MEMORY_EVERY`], one `info` look at the
/// machine's memory, handed to `set` (`resource_control::set_vm_memory`). It only runs after a
/// stats read, so it never starts or wakes the machine. A failed or unreadable answer sets
/// nothing: until a look said otherwise, nothing is capped. Answers whether it set a size.
pub fn look_at_memory(last: &std::sync::Mutex<Option<std::time::Instant>>, now: std::time::Instant, info: impl FnOnce() -> Option<String>, set: impl FnOnce(u64)) -> bool {
    {
        let mut at = last.lock().unwrap_or_else(|e| e.into_inner());
        if at.is_some_and(|t| now.saturating_duration_since(t) < MEMORY_EVERY) {
            return false;
        }
        *at = Some(now);
    }
    match info().as_deref().and_then(parse_mem_total) {
        Some(mb) => {
            set(mb);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    #[test]
    fn the_machines_memory_reaches_the_budgets_and_is_looked_at_again_only_after_a_while() {
        let last = Mutex::new(None);
        let start = Instant::now();
        let mut set = Vec::new();
        assert!(look_at_memory(&last, start, || Some("2147483648\n".into()), |mb| set.push(mb)));
        assert_eq!(set, [2048], "a 2 GB machine");
        let asked = std::cell::Cell::new(false);
        let again = look_at_memory(&last, start + Duration::from_secs(60), || {
            asked.set(true);
            Some("4294967296".into())
        }, |mb| set.push(mb));
        assert!(!again && !asked.get(), "no second look inside {MEMORY_EVERY:?}");
        assert!(look_at_memory(&last, start + MEMORY_EVERY, || Some("4294967296".into()), |mb| set.push(mb)));
        assert_eq!(set, [2048, 4096], "a resized machine is seen on the next look");
    }

    #[test]
    fn no_answer_or_an_unreadable_one_caps_nothing() {
        let start = Instant::now();
        for answer in [None, Some(String::new()), Some("Error: machine not running".to_string()), Some("0".to_string())] {
            let last = Mutex::new(None);
            let mut set = Vec::new();
            assert!(!look_at_memory(&last, start, || answer.clone(), |mb| set.push(mb)), "{answer:?}");
            assert!(set.is_empty(), "{answer:?} set a size");
        }
        assert_eq!(parse_mem_total(" 8589934592 "), Some(8192));
    }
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

/// A kind cluster's first node.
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
    let ask = |args: Vec<String>| {
        let mut cmd = std::process::Command::new(kubectl);
        cmd.args(args);
        engine::run_limited(cmd, POD_LIMIT)
    };
    let listed = ask(nodes_args(kubeconfig))?;
    let mut all = Vec::new();
    for node in nodes_in(if listed.ok { &listed.stdout } else { "" }, cluster) {
        let ran = ask(summary_args(&node, kubeconfig))?;
        if ran.ok {
            all.extend(parse_summary(&ran.stdout));
        }
    }
    Ok(all)
}

/// `kubectl` arguments that list a cluster's nodes: it may have up to three.
fn nodes_args(kubeconfig: &std::path::Path) -> Vec<String> {
    vec!["get".into(), "nodes".into(), "--output".into(), "name".into(), "--kubeconfig".into(), kubeconfig.to_string_lossy().into_owned()]
}

/// The nodes in [`nodes_args`]' answer (`node/<name>`); the control plane when it named none.
fn nodes_in(said: &str, cluster: &str) -> Vec<String> {
    let names: Vec<String> = said.lines().filter_map(|line| line.trim().strip_prefix("node/")).map(String::from).collect();
    if names.is_empty() { vec![node_of(cluster)] } else { names }
}

#[cfg(test)]
mod node_tests {
    use super::*;

    #[test]
    fn a_clusters_node_is_counted_beside_the_containers() {
        let line = |name: &str, mem: u64| format!("{{\"Name\":\"{name}\",\"MemUsage\":{mem}}}\n");
        let both = parse(&with_nodes(line("shop-web", 5), Some(&line("ducky-x-control-plane", 7))));
        assert_eq!(both.iter().map(|s| (s.name.as_str(), s.mem)).collect::<Vec<_>>(), [("shop-web", 5), ("ducky-x-control-plane", 7)]);
        assert_eq!(parse(&with_nodes(String::new(), Some(&line("n", 1)))).len(), 1, "a cluster and no container");
        assert_eq!(parse(&with_nodes(line("shop-web", 5), None)).len(), 1);
    }

    #[test]
    fn every_node_of_a_cluster_is_asked() {
        assert_eq!(nodes_in("node/ducky-x-control-plane\nnode/ducky-x-worker\n", "ducky-x"), ["ducky-x-control-plane", "ducky-x-worker"]);
        assert_eq!(nodes_in("", "ducky-x"), ["ducky-x-control-plane"]);
    }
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
