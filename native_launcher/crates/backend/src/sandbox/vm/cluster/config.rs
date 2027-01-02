//! What a cluster is made from: this PC's facts, the machine's arguments and kind's configuration.

use super::*;

/// The refusal for a PC that can't have a real cluster, in the words agents see.
pub fn unavailable(reason: &str) -> String {
    format!("A real cluster isn't available on this PC: {reason}. Use sandbox_kube_apply.")
}

/// What decides whether this PC may have a cluster machine at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    pub target: Option<Target>,
    /// Usable RAM in bytes; 0 when unknown (never refuse on a guess).
    pub memory_bytes: u64,
    /// Windows only: WSL's readiness reason (S8.5), None when ready.
    pub wsl_reason: Option<String>,
    /// Windows only: `wsl --version`'s WSL version.
    pub wsl_version: Option<(u32, u32, u32)>,
}

/// The refusal for `facts`, checked before anything is downloaded or created.
pub fn refusal(facts: &Facts) -> Option<String> {
    if facts.memory_bytes != 0 && facts.memory_bytes < MIN_PC_MEMORY_BYTES {
        return Some(SMALL_PC.into());
    }
    if facts.target == Some(Target { os: Os::Windows, arch: Arch::Arm64 }) {
        return Some(WINDOWS_ARM64.into());
    }
    if let Some(reason) = kind::missing_build(facts.target) {
        return Some(unavailable(&reason));
    }
    if facts.target.map(|t| t.os) != Some(Os::Windows) {
        return None;
    }
    if let Some(reason) = &facts.wsl_reason {
        return Some(unavailable(&format!("WSL isn't ready ({})", reason.trim_end_matches('.'))));
    }
    match facts.wsl_version {
        Some(have) if have >= MIN_WSL_ROOTFUL => None,
        have => {
            let (a, b, c) = MIN_WSL_ROOTFUL;
            let seen = have.map_or("an unknown version".to_string(), |(x, y, z)| format!("{x}.{y}.{z}"));
            Some(format!("A real cluster needs WSL {a}.{b}.{c} or later (this PC has {seen}). Update WSL in the Sandbox tab, or use sandbox_kube_apply."))
        }
    }
}

/// The first `x.y.z` on the first line of `wsl --version` (its wording is localized).
pub fn parse_wsl_version(text: &str) -> Option<(u32, u32, u32)> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    line.split(|c: char| !(c.is_ascii_digit() || c == '.')).find_map(|word| {
        let mut parts = word.split('.').map(|part| part.parse::<u32>().ok());
        match (parts.next().flatten(), parts.next().flatten(), parts.next().flatten()) {
            (Some(a), Some(b), Some(c)) => Some((a, b, c)),
            _ => None,
        }
    })
}

/// `podman machine init` for the cluster machine: rootful (S1.5), its own limits, no volumes.
pub fn windows_init_args(name: &str) -> Vec<String> {
    let mut args: Vec<String> = ["machine", "init", name, "--now", "--rootful"].map(String::from).into();
    for (flag, value) in [("--cpus", CPUS), ("--memory", MEMORY_MB), ("--disk-size", DISK_GB)] {
        args.push(flag.into());
        args.push(value.to_string());
    }
    args
}

/// Root script for the Windows machine: automount off with no fstab drives, interop off (no
/// Windows programs from inside), the nft modules kind's bridge needs. Takes effect on restart.
pub fn hide_drives_script() -> String {
    format!(
        "set -e; touch /etc/wsl.conf /etc/fstab; cp -n /etc/wsl.conf /etc/wsl.conf.ducky-orig; \
         awk '/^\\[/{{skip=($0==\"[automount]\"||$0==\"[interop]\")}} !skip' /etc/wsl.conf.ducky-orig > /etc/wsl.conf; \
         printf '\\n[automount]\\nenabled=false\\nmountFsTab=false\\n\\n[interop]\\nenabled=false\\nappendWindowsPath=false\\n' >> /etc/wsl.conf; \
         grep -v ' drvfs ' /etc/fstab > /etc/fstab.ducky-new || true; mv /etc/fstab.ducky-new /etc/fstab; \
         printf '%s\\n' {NFT_MODULES} | tr ' ' '\\n' > /etc/modules-load.d/ducky-k8s.conf; echo ducky-k8s-hidden"
    )
}

/// `podman machine ssh <machine> [sudo] sh -c '<script>'`. ssh joins its arguments into one
/// remote line, so the script travels as one quoted word: unquoted, only its first word ran
/// under `sh -c` (as root) and the rest as the plain user, so `wsl.conf` was never written
/// and the drives stayed mounted.
pub fn podman_ssh_args(machine: &str, root: bool, script: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["machine".into(), "ssh".into(), machine.into()];
    if root {
        args.push("sudo".into());
    }
    args.extend(["sh".into(), "-c".into(), wsl::quote(script)]);
    args
}

/// `limactl start` for the macOS cluster VM: Lima's Podman template with every mount removed.
/// Its CPUs follow the sandbox VM's test override ([`super::super::macos::CPU_OVERRIDE_ENV`], 1 to
/// [`CPUS`]): GitHub's Intel Macs boot a `vz` guest only with one CPU (Lima's own CI), and the
/// cluster VM with two never came up there or ran kubeadm too slowly to answer one write.
pub fn lima_create_args(instance: &str) -> Vec<String> {
    lima_create_args_with(instance, std::env::var(super::super::macos::CPU_OVERRIDE_ENV).ok().as_deref())
}

/// [`lima_create_args`] with the override given.
pub fn lima_create_args_with(instance: &str, cpu_override: Option<&str>) -> Vec<String> {
    let cpus = cpu_override.and_then(|value| value.trim().parse::<u32>().ok()).filter(|count| (1..=CPUS).contains(count)).unwrap_or(CPUS);
    vec![
        "start".into(),
        "--tty=false".into(),
        format!("--name={instance}"),
        format!("--vm-type={}", super::super::macos::vm_type()),
        format!("--cpus={cpus}"),
        format!("--memory={}", MEMORY_MB / 1024),
        format!("--disk={DISK_GB}"),
        "--mount-none".into(),
        "template:podman".into(),
    ]
}

/// The podman network kind puts every cluster's node on: two clusters share it.
pub const KIND_NETWORK: &str = "kind";

/// Root script in the cluster machine: the subnets of [`KIND_NETWORK`], on one line.
pub(super) const KIND_SUBNETS: &str = "podman network inspect kind --format '{{range .Subnets}}{{.Subnet}} {{end}}'";

/// The IPv4 subnet in what [`KIND_SUBNETS`] printed (kind's network has an IPv6 one too).
pub(super) fn node_subnet(said: &str) -> Option<&str> {
    said.split_whitespace().find(|subnet| {
        subnet.split_once('/').is_some_and(|(ip, bits)| ip.parse::<std::net::Ipv4Addr>().is_ok() && bits.parse::<u8>().is_ok_and(|bits| (1..=32).contains(&bits)))
    })
}

/// Root script in the cluster machine: load the home-network block for `subnet` into `node`'s own
/// namespace, then print what is loaded there ([`windows::node_lan_closed`] reads it). One word
/// per line: the script crosses ssh as a single line.
pub(super) fn node_lan_script(node: &str, subnet: &str) -> String {
    let rules: Vec<String> = windows::node_lan_rules(subnet).lines().map(wsl::quote).collect();
    format!("{}; printf '%s\\n' {} | podman exec -i {node} nft -f - && podman exec {node} nft list table inet ducky_lan", windows::LAN_MODULES_SCRIPT, rules.join(" "))
}

/// Root script in the cluster machine: `node` never starts with the machine, whatever kind made it
/// with; only Ducky starts it. An older Podman can't change that, which is no reason to stop.
pub(super) fn no_restart_script(node: &str) -> String {
    format!("podman update --restart=no {node} >/dev/null 2>&1 || true")
}

/// A create that failed because the `kind` network's DNS (aardvark-dns) still held port 53
/// from a cluster deleted a moment before (`failed to bind udp listener on [...]:53`).
pub(super) fn stale_dns(error: &str) -> bool {
    error.contains("aardvark") && error.contains(":53") && error.contains("Address already in use")
}

/// At most this many clusters run at once (the clusters' budget is 4 GB and 2 cores).
pub const MAX_CLUSTERS: usize = 2;
/// The share of the clusters' budget a cluster of one node gets; [`cluster_share`] has the others.
pub const CLUSTER_SHARE: Budget = Budget { memory_mb: MEMORY_MB as u64 / MAX_CLUSTERS as u64, cpus: CPUS / MAX_CLUSTERS as u32 };
pub(super) const CREATE_SECONDS: u64 = 600;
/// A `kind create` downloads the node image first (hundreds of MB, from nothing at each try); its
/// other steps have limits of kind's own.
pub(super) const FIRST_CREATE_SECONDS: u64 = 60 * 60;
pub(super) const DELETE_SECONDS: u64 = 300;
pub(super) const LOAD_SECONDS: u64 = 600;
/// How long a cluster that was started again gets until its nodes are Ready (13 s measured), and
/// how often it is asked: its API refuses every connection for the first seconds.
pub(super) const READY_WAIT: Duration = Duration::from_secs(180);
pub(super) const READY_LOOK: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 2000 });
/// How often a node is stopped that Podman killed but didn't see die in time: on a busy PC a whole
/// node takes longer to end than Podman waits.
pub(super) const STOP_TRIES: u32 = 5;
pub(super) const STILL_DYING: &str = "did not die within";
/// What a removal does, said in every answer of one.
pub const STOP_EXPLAINED: &str = "Removing deletes this sandbox's disposable test cluster and everything in it (pods, services, claims). Built images and named volumes outside it stay.";
/// What [`ClusterMachine::halt_cluster`] does, said in its answer.
pub const HALT_EXPLAINED: &str = "The cluster is stopped and uses no memory. Everything in it is kept and comes back with the next start.";
/// What a delete in a stopped cluster adds to its answer.
pub(super) const HALTED_AGAIN: &str = "The cluster was stopped before this, so it is stopped again.";
/// The answer to a command for a cluster that was stopped on purpose.
pub const HALTED: &str = "This sandbox's cluster is stopped; its work is kept. Start it with sandbox_k8s_start.";
pub const NO_CLUSTER: &str = "This sandbox has no cluster. Start one with sandbox_k8s_start.";

/// The kind cluster for one sandbox: `ducky-<chat>-<hash of chat and sandbox>`, short enough
/// for its node's host name and stable across restarts.
pub fn cluster_name(owner: &OwnerKey) -> String {
    let chat: String = owner.chat.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).take(12).collect();
    // FNV-1a: stable across Rust versions, unlike std's hasher.
    let hash = format!("{}\0{}", owner.chat, owner.sandbox).bytes().fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    let chat = chat.trim_matches('-');
    format!("ducky-{}-{hash:08x}", if chat.is_empty() { "chat" } else { chat })
}

/// The image name a chat's build gets (`vm::build::image_name`): `ducky-<first 8 of chat>/<tag>`.
pub fn image_for(owner: &OwnerKey, tag: &str) -> Result<String, String> {
    let (name, version) = tag.split_once(':').unwrap_or((tag, ""));
    let part = |s: &str, first: bool| !s.is_empty() && s.len() <= 62 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)) && (!first || s.as_bytes()[0].is_ascii_alphanumeric());
    if !part(name, true) || name.bytes().any(|b| b.is_ascii_uppercase()) || (tag.contains(':') && !part(version, false)) {
        return Err(format!("{tag:?} is not one of this sandbox's image tags (lowercase name, optional :version)"));
    }
    Ok(format!("ducky-{}/{tag}", owner.chat.chars().take(8).collect::<String>().to_lowercase()))
}

/// The name a pod file gives a loaded image: Podman keeps a built `ducky-<chat>/<tag>` as
/// `localhost/ducky-<chat>/<tag>` and the archive carries that name into the cluster, where a
/// name without a registry would mean Docker Hub.
pub fn cluster_image(image: &str) -> String {
    format!("localhost/{image}")
}

/// kind's cluster config: the API on 127.0.0.1 only, one control plane and the other nodes as
/// workers, each on the chosen version's image, nothing of the PC mounted.
pub fn kind_config(config: &Config) -> String {
    let mut out = String::from("kind: Cluster\napiVersion: kind.x-k8s.io/v1alpha4\nnetworking:\n  apiServerAddress: \"127.0.0.1\"\nnodes:\n");
    for at in 0..config.nodes.max(1) {
        out += &format!("{NODE_LINE}{}\n  image: \"{}\"\n", if at == 0 { "control-plane" } else { "worker" }, config.image);
    }
    out
}

/// How each node starts in [`kind_config`].
pub(super) const NODE_LINE: &str = "- role: ";

/// The budget of a cluster of `nodes`. Two of them fit beside each other with one node each; a
/// bigger one has the machine for itself, both cores included.
pub fn cluster_share(nodes: u32) -> Budget {
    Budget { memory_mb: cluster_options::need_mb(nodes), cpus: (CLUSTER_SHARE.cpus * nodes).min(CPUS) }
}

/// `node`'s part of its cluster's budget: the parts add up to [`cluster_share`]'s memory.
pub(super) fn node_share(node: &str) -> Budget {
    let first = cluster_options::need_mb(1);
    Budget { memory_mb: if node.ends_with(CONTROL) { first } else { cluster_options::need_mb(2) - first }, cpus: CLUSTER_SHARE.cpus }
}

/// How kind names a cluster's first node, after the cluster's own name.
pub(super) const CONTROL: &str = "-control-plane";

/// Root script in the cluster machine: the state and name of every kind node, stopped ones too.
pub(super) const KIND_NODES: &str = "podman ps -a --filter label=io.x-k8s.kind.cluster --format '{{.State}} {{.Names}}'";

/// One node container of a kind cluster.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KindNode {
    pub(super) cluster: String,
    pub(super) name: String,
    pub(super) up: bool,
}

/// The nodes in what [`KIND_NODES`] printed, each cluster's control plane first. kind names them
/// `<cluster>-control-plane`, `<cluster>-worker`, `<cluster>-worker2`; other names are left out.
pub(super) fn kind_nodes(said: &str) -> Vec<KindNode> {
    let mut out: Vec<KindNode> = said
        .lines()
        .filter_map(|line| {
            let (state, name) = line.trim().split_once(' ')?;
            let worker = || name.rsplit_once("-worker").filter(|(_, at)| at.bytes().all(|b| b.is_ascii_digit())).map(|(cluster, _)| cluster);
            let cluster = name.strip_suffix(CONTROL).or_else(worker)?;
            Some(KindNode { cluster: cluster.into(), name: name.into(), up: state == "running" })
        })
        .collect();
    out.sort_by_key(|node| (node.cluster.clone(), !node.name.ends_with(CONTROL), node.name.clone()));
    out
}

/// The names of `cluster`'s nodes in `there`, its control plane first.
pub(super) fn nodes_of(there: &[KindNode], cluster: &str) -> Vec<String> {
    there.iter().filter(|node| node.cluster == cluster).map(|node| node.name.clone()).collect()
}

/// Why a cluster of `nodes` has no room within `budget` MB, or None. The clusters in `starting`
/// and those with a running node hold their shares; a stopped one holds no memory.
pub(super) fn no_room(cluster: &str, nodes: u32, budget: u64, there: &[KindNode], starting: &BTreeMap<String, OwnerKey>) -> Option<String> {
    let up = there.iter().filter(|node| node.up && node.cluster.starts_with("ducky-")).map(|node| &node.cluster);
    let others: std::collections::BTreeSet<&String> = starting.keys().chain(up).filter(|name| *name != cluster).collect();
    let names = others.iter().map(|name| name.as_str()).collect::<Vec<_>>().join(", ");
    if others.len() >= MAX_CLUSTERS {
        return Some(format!("{MAX_CLUSTERS} clusters are already running ({names}). Stop one with sandbox_k8s_stop first."));
    }
    let used: u64 = others.iter().map(|other| cluster_share(nodes_of(there, other).len().max(1) as u32).memory_mb).sum();
    let (need, free) = (cluster_share(nodes).memory_mb, budget.saturating_sub(used));
    if need <= free {
        return None;
    }
    let fits = match cluster_options::nodes_that_fit(free) {
        0 => "Not even one node fits.".to_string(),
        fits => format!("Up to {fits} node(s) fit."),
    };
    let stop = if names.is_empty() { String::new() } else { format!(" {names} runs too: stop it with sandbox_k8s_stop for more room.") };
    Some(format!("A cluster of {nodes} node(s) needs {need} MB and {free} MB of the clusters' {budget} MB are free. {fits}{stop}"))
}

/// The cluster machine's own memory, as its kernel says it.
pub(super) const VM_MEMORY: &str = "grep MemTotal /proc/meminfo";
/// What a machine given [`MEMORY_MB`] says at least: its kernel keeps some for itself.
pub(super) const FULL_VM_MB: u64 = MEMORY_MB as u64 * 7 / 8;

/// Why a cluster of `nodes` is too much for the machine whose [`VM_MEMORY`] is `said`: more than
/// one node was only ever measured in a machine with all of [`MEMORY_MB`].
pub(super) fn small_vm(nodes: u32, said: &str) -> Option<String> {
    let mb = said.split_whitespace().nth(1).and_then(|kb| kb.parse::<u64>().ok()).unwrap_or(0) / 1024;
    (nodes > 1 && mb < FULL_VM_MB).then(|| format!("A cluster of {nodes} nodes needs a cluster machine with {MEMORY_MB} MB; this one has {mb} MB. 1 node fits."))
}
