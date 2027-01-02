//! The real cluster's own machine (S7.9). kind runs privileged node containers, so it never
//! shares a machine with the PC's drives: Windows gets a second, rootful Podman machine
//! `<name>-k8s` with WSL automount and interop off; macOS and Linux a second Lima VM with no
//! mounts (`vz` on macOS, QEMU with KVM on Linux), never the PC's own Podman. Made on first cluster use, checked after every start (a WSL update could
//! turn automount back on), stopped after 10 idle minutes and once Ducky has closed (`at_close`).
//! Images reach it only through `kind load image-archive` (S7.10). On macOS kind, kubectl and
//! helm run inside the VM as root ([`guest_call`]); files cross by `limactl copy`, never a mount,
//! and the VM's firewall blocks the Mac's addresses before a cluster may start.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::super::cluster_options::{self, Config};
use super::super::net_rules::{self, BuildNetwork};
use super::super::runtimes::{self, Arch, Os, Target};
use super::super::{kube_check, resource_control, signatures, wsl};
use super::at_close::Answer;
use super::contracts::{Budget, OwnerKey};
use super::{budget, kind, rootless, windows};

mod config;
mod guest;
mod host;
mod overview;

pub use config::*;
pub use guest::*;
pub use host::*;
pub use overview::*;

/// S1.5: rootless kind on WSL broke (shared cgroup tree, nft-only netavark), so the
/// Windows cluster machine is rootful, which Podman allows from WSL 2.7.5 on.
pub const MIN_WSL_ROOTFUL: (u32, u32, u32) = (2, 7, 5);
pub const CPUS: u32 = 2;
pub const MEMORY_MB: u32 = 4096;
pub const DISK_GB: u32 = 40;
/// Under this much RAM the PC can't hold a 4 GB cluster beside itself. Usable RAM reads a
/// little under the installed amount, so an 8 GB PC (about 7.8 GiB usable) passes.
pub const MIN_PC_MEMORY_BYTES: u64 = 7 * 1024 * 1024 * 1024 + 512 * 1024 * 1024;
pub const IDLE_STOP: Duration = Duration::from_secs(10 * 60);
/// The Lima instance on macOS (Ducky's own VM is `ducky`).
pub const LIMA_INSTANCE: &str = "ducky-k8s";
const INIT_SECONDS: u64 = 900;

pub const SMALL_PC: &str = "A real cluster needs 8 GB of memory.";
pub const WINDOWS_ARM64: &str = "A real cluster isn't available on Windows ARM64 yet. Use sandbox_kube_apply.";
pub const SETTING_UP: &str = "Ducky is setting up the cluster machine. Try again in a minute.";
/// Between the mount table and the listing of `/mnt/c` and `/Users` in the drive check.
const LISTED: &str = "ducky-drives-listed";
/// The kernel modules netavark's nftables bridge needs (S1.5: not autoloaded in WSL).
const NFT_MODULES: &str = "nft_fib nft_fib_ipv4 nft_fib_inet";
/// Root script: make and drop a bridge network the way kind does; prints `ducky-bridge-ok`.
pub const BRIDGE_CHECK: &str = "podman network rm -f ducky-bridge-check >/dev/null 2>&1; podman network create ducky-bridge-check >/dev/null && podman network rm ducky-bridge-check >/dev/null && echo ducky-bridge-ok";

/// One platform's machine. Every call is the machine's own; the PC is never touched.
#[allow(async_fn_in_trait)]
pub trait Host: Send + Sync {
    /// Facts for [`refusal`]; cheap, starts nothing.
    async fn facts(&self) -> Facts;
    /// Platform checks and binaries (Podman, Lima) beyond the facts; Err is the refusal.
    async fn prepare(&self) -> Result<(), String>;
    /// kind, kubectl and helm, downloaded on first use.
    async fn tools(&self) -> Result<kind::Tools, String>;
    fn name(&self) -> String;
    async fn exists(&self) -> bool;
    /// Make the machine, drives hidden from the start; it is running after this.
    async fn create(&self) -> Result<(), String>;
    async fn start(&self) -> Result<(), String>;
    async fn stop(&self) -> Result<(), String>;
    /// Delete the machine: one that failed a check is never kept.
    async fn remove(&self) -> Result<(), String>;
    /// Can kind's bridge network be made here? Err is why not (S1.5: nft_fib missing).
    async fn bridge_check(&self) -> Result<(), String> {
        Ok(())
    }
    /// A shell script in the machine (as root when `root`); Ok(stdout).
    async fn shell(&self, root: bool, script: &str) -> Result<String, String>;
    /// False where the machine is the person's own Linux (nothing to check: no mounts made).
    fn has_own_machine(&self) -> bool {
        true
    }
    /// Err when kind, kubectl and helm can't run against this machine yet (the reason).
    fn runs_kind(&self) -> Result<(), String> {
        Ok(())
    }
    /// kind, kubectl or helm (`exe`) against the cluster machine; Ok(stdout).
    async fn tool(&self, exe: &Path, args: &[String], seconds: u64) -> Result<String, String>;
    /// `podman save` of a chat's built image (in Ducky's image engine) into `dest`.
    async fn save_image(&self, image: &str, dest: &Path) -> Result<(), String>;
    /// Hold a node container to its share of the clusters' budget (S6.13).
    async fn limit_node(&self, node: &str, share: Budget) -> Result<(), String>;
    /// `podman start|stop <node>`: a kind node container in the cluster machine.
    async fn node(&self, verb: &str, node: &str) -> Result<(), String>;
    /// `podman network rm <network>` in the cluster machine (never forced: a network a
    /// container still uses is refused by Podman itself).
    async fn network_rm(&self, network: &str) -> Result<(), String>;
    /// What the project's network rule lets its programs reach.
    fn network(&self, owner: &OwnerKey) -> BuildNetwork {
        net_rules::for_build(&owner.chat, &owner.sandbox)
    }
    /// The project has a list of allowed images; one that can't be read counts as one.
    async fn has_image_list(&self, owner: &OwnerKey) -> bool {
        let list = signatures::agent(json!({"action": "list"}), json!({"conv_id": owner.chat})).await;
        list["code"] != "unsupported" && (list["ok"] != true || list["images"].as_array().is_some_and(|images| !images.is_empty()))
    }
    /// An address that kubectl or helm would fetch leads to this PC or the home network: they run
    /// on the PC, where the VM's own block doesn't reach.
    async fn leads_home(&self, link: &str) -> bool {
        crate::sandbox::fetch::leads_home(link).await
    }
    /// The list's answer for one image, as every other pull asks it.
    async fn listed(&self, owner: &OwnerKey, image: &str) -> Result<(), String> {
        let (chat, image) = (owner.chat.clone(), image.to_string());
        tokio::task::spawn_blocking(move || signatures::listed(&chat, &image)).await.unwrap_or_else(|error| Err(error.to_string()))
    }
    /// The Kubernetes version and the number of nodes chosen for `owner`'s cluster.
    fn config(&self, owner: &OwnerKey) -> Config {
        cluster_options::config_for(owner)
    }
    /// The memory all clusters may use: the person's Clusters budget, never more than the machine has.
    fn budget_mb(&self) -> u64 {
        budget::cluster_budget(resource_control::now().settings.clusters).budget.memory_mb.min(u64::from(MEMORY_MB))
    }
}

/// The ssh to a guest was dropped before any command ran (the guest still booting), as
/// opposed to a command that ran and failed.
fn ssh_dropped(reason: &str) -> bool {
    ["kex_exchange_identification", "Connection reset by peer", "Connection closed by remote host", "Connection refused"].iter().any(|said| reason.contains(said))
}

#[derive(Debug)]
struct Idle {
    up: bool,
    clusters: u32,
    since: Instant,
}

/// One cluster machine: setup one at a time, idle tracking for the 10-minute stop, and the
/// clusters on it (one per sandbox, at most [`MAX_CLUSTERS`]).
pub struct ClusterMachine<H: Host> {
    pub host: H,
    busy: tokio::sync::Mutex<()>,
    idle: Mutex<Idle>,
    tools: Mutex<Option<kind::Tools>>,
    /// Running or starting clusters by name.
    clusters: Mutex<BTreeMap<String, OwnerKey>>,
    /// Kubeconfigs and kind configs: Ducky's data folder, never a sandbox.
    kube_dir: PathBuf,
    /// The machine's start lock ([`start_lock`]): one cluster bring-up at a time.
    start_lock: PathBuf,
    /// This process's share of the machine's [`USERS_LOCK`] file, held while it has the machine up.
    share: Mutex<Option<std::fs::File>>,
}

/// How long a cluster start waits for another start on the same machine to finish.
const START_WAIT: Duration = Duration::from_secs(CREATE_SECONDS * 2);

/// How long a start waits for a stop of the machine: the polite one and the forced one.
const STOP_WAIT: Duration = Duration::from_secs(300);

/// `<machine>` + this, beside the start locks: every process that has the machine up holds a share
/// of it, and the stop after a close holds it alone ([`ClusterMachine::stop_free`]).
pub const USERS_LOCK: &str = ".users.lock";

/// The machine has no container but kind's nodes: a cluster runs when this prints one.
const NODES_UP: &str = "podman ps -q";
/// Why a stop leaves the machine on: somebody's cluster is at work in it.
const CLUSTER_RUNS: &str = "a cluster runs on it";

/// The cluster machines' lock files: this user's temp folder, which every Ducky data folder on
/// the PC shares (each live case has a data folder of its own, while the Mac's cluster VM is one
/// per user).
pub fn locks_dir() -> PathBuf {
    std::env::temp_dir().join("uefn-ducky-cluster-starts")
}

/// Where every backend that uses the cluster machine `name` waits its turn to bring a cluster up.
pub fn start_lock(name: &str) -> PathBuf {
    locks_dir().join(format!("{name}.lock"))
}

/// The lock file `path`, made when it isn't there. None: it can't be opened, and who asked goes on
/// without it.
#[allow(clippy::disallowed_methods)] // one small file, opened in spawn_blocking
async fn open_lock(path: PathBuf) -> Option<std::fs::File> {
    let opened = tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::OpenOptions::new().create(true).append(true).read(true).open(&path)
    });
    opened.await.ok().and_then(Result::ok)
}

impl<H: Host> ClusterMachine<H> {
    pub fn new(host: H) -> Self {
        let lock = start_lock(&host.name());
        Self { start_lock: lock, ..Self::with_dir(host, crate::app_data_dir().join("k8s")) }
    }

    /// A machine whose start lock is in `kube_dir` (tests: each has its own).
    pub fn with_dir(host: H, kube_dir: PathBuf) -> Self {
        Self {
            host,
            busy: tokio::sync::Mutex::new(()),
            idle: Mutex::new(Idle { up: false, clusters: 0, since: Instant::now() }),
            tools: Mutex::new(None),
            clusters: Mutex::new(BTreeMap::new()),
            start_lock: kube_dir.join("cluster-start.lock"),
            kube_dir,
            share: Mutex::new(None),
        }
    }

    /// This start's turn on the machine: the start lock, held while its cluster comes up. None
    /// when the lock file can't be opened (the start goes on without it, as before); Err when
    /// another start held it past [`START_WAIT`].
    async fn start_turn(&self) -> Result<Option<std::fs::File>, String> {
        let Some(file) = open_lock(self.start_lock.clone()).await else {
            eprintln!("sandbox_k8s: pid {} starts a cluster without the machine's start lock ({})", std::process::id(), self.start_lock.display());
            return Ok(None);
        };
        let deadline = Instant::now() + START_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(250)).await,
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(format!("Another cluster on this machine was still starting after {} s, so this one waited and made nothing. Try sandbox_k8s_start again.", START_WAIT.as_secs()))
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    eprintln!("sandbox_k8s: pid {} starts a cluster without the machine's start lock ({error})", std::process::id());
                    return Ok(None);
                }
            }
        }
    }

    /// The machine's [`USERS_LOCK`] file. Its name is known once the host is prepared.
    fn users_lock(&self) -> PathBuf {
        self.start_lock.with_file_name(format!("{}{USERS_LOCK}", self.host.name()))
    }

    fn share(&self) -> std::sync::MutexGuard<'_, Option<std::fs::File>> {
        self.share.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// This process has the machine up from here on: its share, once. A stop under way (a Ducky
    /// closed a moment ago) is waited out first: started in the middle of it, the machine failed
    /// or still saw the PC's drives. Err when it was still stopping after [`STOP_WAIT`].
    async fn take_share(&self) -> Result<(), String> {
        if self.share().is_some() {
            return Ok(());
        }
        let Some(file) = open_lock(self.users_lock()).await else { return Ok(()) };
        let deadline = Instant::now() + STOP_WAIT;
        loop {
            match file.try_lock_shared() {
                Ok(()) => {
                    *self.share() = Some(file);
                    return Ok(());
                }
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(250)).await,
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(format!("The cluster machine was still stopping after {} s. Try sandbox_k8s_start again.", STOP_WAIT.as_secs()))
                }
                Err(std::fs::TryLockError::Error(_)) => return Ok(()),
            }
        }
    }

    /// The kubeconfig that controls `cluster`: in Ducky's data folder, never in a sandbox.
    pub fn kubeconfig(&self, cluster: &str) -> PathBuf {
        self.kube_dir.join(format!("{cluster}.kubeconfig"))
    }

    fn mark(&self, up: bool) {
        let mut idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
        idle.up = up;
        idle.since = Instant::now();
        if !up {
            idle.clusters = 0;
            drop(self.share().take());
        }
    }

    /// S7.10 calls this when a cluster comes up on the machine.
    pub fn cluster_started(&self) {
        {
            let mut idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
            idle.clusters += 1;
            idle.since = Instant::now();
        }
        super::super::inventory::clusters_changed();
    }

    /// S7.10 calls this when a cluster is deleted; the idle clock starts again.
    pub fn cluster_stopped(&self) {
        {
            let mut idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
            idle.clusters = idle.clusters.saturating_sub(1);
            idle.since = Instant::now();
        }
        super::super::inventory::clusters_changed();
    }

    /// The machine is up with no cluster and has been for [`IDLE_STOP`].
    pub fn idle_expired(&self, now: Instant) -> bool {
        let idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
        idle.up && idle.clusters == 0 && now.saturating_duration_since(idle.since) >= IDLE_STOP
    }

    pub fn is_up(&self) -> bool {
        self.idle.lock().unwrap_or_else(|poison| poison.into_inner()).up
    }

    /// Start (first time: create) the machine and prove the PC's drives are hidden. A second
    /// caller during setup gets [`SETTING_UP`] at once instead of a second setup.
    pub async fn ensure(&self) -> Value {
        let facts = self.host.facts().await;
        if let Some(reason) = refusal(&facts) {
            return json!({"ok": false, "refused": true, "error": reason});
        }
        let Ok(_held) = self.busy.try_lock() else {
            return json!({"ok": false, "setting_up": true, "error": SETTING_UP});
        };
        if let Err(reason) = self.host.prepare().await {
            return json!({"ok": false, "refused": true, "error": reason});
        }
        let tools = match self.host.tools().await {
            Ok(tools) => tools,
            Err(error) => return json!({"ok": false, "error": error}),
        };
        let name = self.host.name();
        if let Err(error) = self.take_share().await {
            return json!({"ok": false, "error": error});
        }
        let already = self.host.exists().await;
        let up = if already { self.host.start().await } else { self.host.create().await };
        if let Err(error) = up {
            if !self.is_up() {
                drop(self.share().take());
            }
            return json!({"ok": false, "error": format!("Setting up the cluster machine {name} failed: {error}")});
        }
        let failed = if !self.host.has_own_machine() {
            None
        } else if !drives_hidden(&self.host.shell(false, &drive_check_script()).await) {
            Some(format!("the cluster machine {name} can still see the PC's drives"))
        } else {
            self.host.bridge_check().await.err().map(|why| format!("the cluster machine {name} can't make kind's bridge network ({why})"))
        };
        if let Some(reason) = failed {
            let _ = self.host.stop().await;
            let _ = self.host.remove().await;
            self.mark(false);
            return json!({"ok": false, "refused": true, "error": unavailable(&reason)});
        }
        self.mark(true);
        if already {
            self.keep_halted_down().await;
        }
        // Every start comes here, on whatever runtime its caller made: the watch has its own.
        // Tests' machines are their own, never the app's, so they start none.
        if !cfg!(test) {
            watch_idle();
        }
        *self.tools.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(tools.clone());
        json!({
            "ok": true, "machine": name, "drives_hidden": true, "already": already,
            "kind": tools.kind.to_string_lossy(), "kubectl": tools.kubectl.to_string_lossy(), "helm": tools.helm.to_string_lossy(),
        })
    }

    /// The machine just started: a node of a cluster that was stopped on purpose which came up
    /// with it is stopped again. Skipped while another backend brings a cluster up.
    async fn keep_halted_down(&self) {
        let Some(turn) = open_lock(self.start_lock.clone()).await else { return };
        if turn.try_lock().is_err() {
            return;
        }
        let mut halted = Vec::new();
        for (cluster, _) in self.kept_owners() {
            if self.halted(&cluster).await {
                halted.push(cluster);
            }
        }
        if halted.is_empty() {
            return;
        }
        let Ok(said) = self.host.shell(true, KIND_NODES).await else { return };
        let up: Vec<String> = kind_nodes(&said).into_iter().filter(|node| node.up && halted.contains(&node.cluster)).map(|node| node.name).collect();
        if let Err(why) = self.stop_nodes(&up).await {
            tracing::warn!("a stopped cluster came up with its machine and could not be stopped again: {why}");
        }
    }

    /// Stop the machine (idle); waits for a setup in progress.
    pub async fn stop(&self) -> Result<(), String> {
        let _held = self.busy.lock().await;
        if !self.is_up() {
            return Ok(());
        }
        let done = if self.host.has_own_machine() { self.host.stop().await } else { Ok(()) };
        self.mark(false);
        done
    }

    /// One idle check: stops the machine when [`Self::idle_expired`]. True when it stopped.
    pub async fn stop_if_idle(&self, now: Instant) -> bool {
        self.idle_expired(now) && self.stop().await.is_ok()
    }

    /// Ducky is closing: this process has the machine up with no cluster running or starting on
    /// it, and no setup or stop in flight. Read from memory, so the close waits for nothing.
    pub fn free_at_close(&self) -> bool {
        let Ok(_held) = self.busy.try_lock() else { return false };
        let empty = {
            let idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
            idle.up && idle.clusters == 0
        };
        empty && self.registry().is_empty() && self.host.has_own_machine()
    }

    /// Ducky has closed ([`super::at_close`]): stop the machine it left up, unless another
    /// process has it up or a cluster runs on it. The users' file is held alone until the machine
    /// is off, so a Ducky opened meanwhile waits for that before it starts it ([`Self::take_share`]).
    pub async fn stop_free(&self) -> Answer {
        if let Err(why) = self.host.prepare().await {
            return Answer::Kept(why);
        }
        let Some(users) = open_lock(self.users_lock()).await else { return Answer::Kept("its lock file can't be opened".into()) };
        if users.try_lock().is_err() {
            return Answer::Kept("another Ducky uses it".into());
        }
        match self.host.shell(true, NODES_UP).await {
            Ok(nodes) if nodes.trim().is_empty() => {}
            Ok(_) => return Answer::Kept(CLUSTER_RUNS.into()),
            // Off already, or it can't say what runs in it.
            Err(why) => return Answer::Kept(format!("it does not answer ({why})")),
        }
        match self.host.stop().await {
            Ok(()) => Answer::Stopped,
            Err(why) => Answer::Failed(why),
        }
    }

    /// The sandbox VM's disk is about to be swapped: this machine goes off first when no cluster
    /// needs it, whoever brought it up. Its own idle stop comes ten minutes later.
    pub async fn make_way(&self) -> Answer {
        if !self.is_up() {
            return self.stop_free().await;
        }
        if !self.free_at_close() {
            return Answer::Kept(CLUSTER_RUNS.into());
        }
        match self.stop().await {
            Ok(()) => Answer::Stopped,
            Err(why) => Answer::Failed(why),
        }
    }
}

/// The cluster commands (S7.10): start, command, load and stop, each scoped to one sandbox.
impl<H: Host> ClusterMachine<H> {
    fn registry(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, OwnerKey>> {
        self.clusters.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Each cluster this install made as (name, owner, running): the registry, plus the owners
    /// kept on disk for clusters from before a restart (not running until first use adopts
    /// them). Reads memory and a few small files only: never starts, ensures or runs anything.
    pub fn clusters(&self) -> Vec<(String, OwnerKey, bool)> {
        let running = self.is_up();
        let mut out: Vec<(String, OwnerKey, bool)> = self.registry().iter().map(|(name, owner)| (name.clone(), owner.clone(), running)).collect();
        for (name, owner) in self.kept_owners() {
            if !out.iter().any(|(listed, ..)| *listed == name) {
                out.push((name, owner, false));
            }
        }
        out
    }

    /// Where `cluster`'s owner is kept, beside its kubeconfig: the registry is in memory only.
    fn owner_file(&self, cluster: &str) -> PathBuf {
        self.kube_dir.join(format!("{cluster}.owner.json"))
    }

    /// `halted`: stopped on purpose, so only a start brings it back, never the next command.
    async fn keep_owner(&self, cluster: &str, owner: &OwnerKey, halted: bool) {
        let _ = tokio::fs::write(self.owner_file(cluster), json!({"chat": owner.chat, "sandbox": owner.sandbox, "halted": halted}).to_string()).await;
    }

    /// `cluster` was stopped on purpose and not started since.
    async fn halted(&self, cluster: &str) -> bool {
        if self.registry().contains_key(cluster) {
            return false;
        }
        let kept = tokio::fs::read_to_string(self.owner_file(cluster)).await.unwrap_or_default();
        serde_json::from_str::<Value>(&kept).is_ok_and(|kept| kept["halted"] == true)
    }

    /// The owners kept on disk; a record whose name isn't `cluster_name(owner)` is ignored.
    #[allow(clippy::disallowed_methods)] // a few small files, read by the inventory's blocking refresh
    fn kept_owners(&self) -> Vec<(String, OwnerKey)> {
        let Ok(entries) = std::fs::read_dir(&self.kube_dir) else { return Vec::new() };
        let mut out: Vec<(String, OwnerKey)> = entries
            .flatten()
            .filter_map(|entry| {
                let file = entry.file_name().to_string_lossy().into_owned();
                let name = file.strip_suffix(".owner.json")?.to_string();
                let kept: Value = serde_json::from_str(&std::fs::read_to_string(entry.path()).ok()?).ok()?;
                let owner = OwnerKey::new(kept["chat"].as_str()?.to_string(), kept["sandbox"].as_str()?.to_string());
                (cluster_name(&owner) == name).then_some((name, owner))
            })
            .collect();
        out.sort();
        out
    }

    /// This sandbox owns `cluster`: Ducky made it (registered, or its kubeconfig is in Ducky's
    /// data folder from before a restart).
    async fn owns(&self, owner: &OwnerKey, cluster: &str) -> bool {
        if self.registry().get(cluster).is_some_and(|o| o == owner) {
            return true;
        }
        tokio::fs::metadata(self.kubeconfig(cluster)).await.is_ok_and(|meta| meta.is_file())
    }

    /// Why `owner`'s project may have no cluster now (`kind::network_refusal`), naming the one it
    /// still has from before the rule.
    async fn network_refusal(&self, owner: &OwnerKey, cluster: &str) -> Option<Value> {
        let network = self.host.network(owner);
        if network == BuildNetwork::Open {
            return None;
        }
        let there = self.owns(owner, cluster).await.then_some(cluster);
        kind::network_refusal(&network, &owner.sandbox, there).map(|error| json!({"ok": false, "refused": true, "error": error}))
    }

    /// The machine up and the tools ready (starting the machine after an idle stop).
    async fn ready_tools(&self) -> Result<kind::Tools, Value> {
        if let Some(tools) = self.tools.lock().unwrap_or_else(|poison| poison.into_inner()).clone().filter(|_| self.is_up()) {
            return Ok(tools);
        }
        let machine = self.ensure().await;
        if machine["ok"] != true {
            return Err(machine);
        }
        self.tools.lock().unwrap_or_else(|poison| poison.into_inner()).clone().ok_or_else(|| json!({"ok": false, "error": "the cluster tools are not ready"}))
    }

    /// The kind clusters in the machine now (`kind get clusters`). Clusters outlive Ducky; this
    /// process's registry doesn't, so this is what a start or a first use after a restart reads.
    async fn existing(&self, tools: &kind::Tools) -> Result<Vec<String>, String> {
        let out = self.host.tool(&tools.kind, &["get".into(), "clusters".into()], kind::COMMAND_TIMEOUT_SECS).await?;
        Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
    }

    /// `sandbox_k8s_start`: this sandbox's kind cluster (one per sandbox, at most two in the
    /// machine), its API on 127.0.0.1, its kubeconfig kept in Ducky's data folder. A cluster
    /// from before a restart is adopted (its node started), never made again.
    pub async fn start_cluster(&self, owner: &OwnerKey) -> Value {
        let cluster = cluster_name(owner);
        if let Some(refused) = self.network_refusal(owner, &cluster).await {
            return refused;
        }
        if self.registry().contains_key(&cluster) {
            return self.already(&cluster).await;
        }
        if let Some((why, fix)) = crate::sandbox::slow_vm::refuses(crate::sandbox::slow_vm::Heavy::Cluster) {
            return json!({"ok": false, "refused": true, "error": why, "fix": fix});
        }
        if let Err(reason) = self.host.runs_kind() {
            return json!({"ok": false, "refused": true, "error": reason});
        }
        // `ensure` asks the platform's checks in `prepare` before anything is downloaded or created.
        let tools = match self.ready_tools().await {
            Ok(tools) => tools,
            Err(answer) => return answer,
        };
        // One bring-up per machine at a time, across every backend on this PC: four kind creates
        // at once in the Mac's 2-core cluster VM all timed out in kubeadm init, the API server
        // too slow for one write (Mac vm-x64-cluster, Dec 2026). Taken before the clusters are
        // listed, so the limit below sees a cluster another backend just made; held until this
        // one is up and capped (or gone).
        let _turn = match self.start_turn().await {
            Ok(turn) => turn,
            Err(why) => return json!({"ok": false, "error": why}),
        };
        let (existing, there) = match self.listed(&tools).await {
            Ok(listed) => listed,
            Err(error) => return json!({"ok": false, "error": format!("Ducky couldn't list the machine's clusters ({error}), so it made none.")}),
        };
        // The name is this sandbox's own (`cluster_name`): listed means it is this sandbox's.
        let adopt = existing.contains(&cluster);
        let config = self.host.config(owner);
        if !adopt && config.nodes > 1 {
            let said = self.host.shell(false, VM_MEMORY).await.unwrap_or_default();
            if let Some(error) = small_vm(config.nodes, &said) {
                return json!({"ok": false, "refused": true, "error": error});
            }
        }
        // None: another start of this sandbox's cluster was first.
        let slot = if adopt { self.take_slot(&cluster, owner, nodes_of(&there, &cluster).len() as u32, u64::from(MEMORY_MB), &there) } else { self.take_slot(&cluster, owner, config.nodes, self.host.budget_mb(), &there) };
        match slot {
            Some(Ok(())) => {}
            Some(Err(error)) => return json!({"ok": false, "refused": true, "error": error}),
            None => return self.already(&cluster).await,
        }
        let answer = if adopt { self.adopt(&cluster, owner, &tools, &nodes_of(&there, &cluster)).await } else { self.create_cluster(&cluster, owner, &tools, &config).await };
        if answer["ok"] == true {
            self.cluster_started();
        } else {
            self.registry().remove(&cluster);
        }
        answer
    }

    /// The kind clusters in the machine and their node containers.
    async fn listed(&self, tools: &kind::Tools) -> Result<(Vec<String>, Vec<KindNode>), String> {
        Ok((self.existing(tools).await?, kind_nodes(&self.host.shell(true, KIND_NODES).await?)))
    }

    /// `cluster` in the registry when a cluster of `nodes` has room ([`no_room`]), held while it
    /// starts, so another start can't race past the limits. None: it is in there already.
    fn take_slot(&self, cluster: &str, owner: &OwnerKey, nodes: u32, budget: u64, there: &[KindNode]) -> Option<Result<(), String>> {
        let mut running = self.registry();
        if running.contains_key(cluster) {
            return None;
        }
        if let Some(error) = no_room(cluster, nodes, budget, there, &running) {
            return Some(Err(error));
        }
        running.insert(cluster.to_string(), owner.clone());
        Some(Ok(()))
    }

    /// The answer for a cluster that runs, its size read from the config kind made it with.
    async fn already(&self, cluster: &str) -> Value {
        let config = tokio::fs::read_to_string(self.kube_dir.join(format!("{cluster}.kind.yaml"))).await.unwrap_or_default();
        let nodes = config.lines().filter(|line| line.starts_with(NODE_LINE)).count().max(1) as u32;
        let share = cluster_share(nodes);
        json!({"ok": true, "cluster": cluster, "already": true, "nodes": nodes, "memory_mb": share.memory_mb, "cpus": share.cpus})
    }

    /// The node held to its share; one retry. Err: it couldn't be, so it must not run.
    async fn cap(&self, node: &str) -> Result<(), String> {
        match self.host.limit_node(node, node_share(node)).await {
            Ok(()) => Ok(()),
            Err(_) => self.host.limit_node(node, node_share(node)).await,
        }
    }

    /// Every one of `nodes` closed to the home network, then held to its share; `start` starts
    /// each first. Err ("be closed to …") ends the sentence of who must take the cluster down.
    async fn hold(&self, nodes: &[String], start: bool) -> Result<(), String> {
        for node in nodes {
            if start {
                self.host.node("start", node).await.map_err(|why| format!("start its node {node} ({why})"))?;
            }
            // First of all: its pods come back with it.
            self.block_lan(node).await.map_err(|why| format!("be closed to your home network ({why})"))?;
        }
        for node in nodes {
            self.cap(node).await.map_err(|why| format!("be held to its memory share ({why})"))?;
            let _ = self.host.shell(true, &no_restart_script(node)).await;
        }
        Ok(())
    }

    /// The home network closed to the pods on `node`, after EACH start of it: the rules sit in the
    /// node's own network namespace, which goes with every stop. Err: they are not all in place, so
    /// the node must not run. The same on every system: the Lima VM's nodes are root's containers
    /// too, so `lan_script`'s rootless chain never sees them, and that VM's own firewall
    /// (`macos::host_block_rules_for`) refuses the PC's addresses only.
    async fn block_lan(&self, node: &str) -> Result<(), String> {
        let said = self.host.shell(true, KIND_SUBNETS).await?;
        let subnet = node_subnet(&said).ok_or_else(|| format!("the subnet of the {KIND_NETWORK} network is unknown ({})", said.trim()))?;
        windows::node_lan_closed(&self.host.shell(true, &node_lan_script(node, subnet)).await?)
    }

    fn started_answer(cluster: &str, nodes: u32) -> Value {
        let share = cluster_share(nodes);
        json!({
            "ok": true, "cluster": cluster, "api": "127.0.0.1", "nodes": nodes,
            "memory_mb": share.memory_mb, "cpus": share.cpus, "memory_capped": true,
            "memory": format!("{nodes} node(s) use up to {} MB and {} core(s) together, of the clusters' {MEMORY_MB} MB and {CPUS} cores", share.memory_mb, share.cpus),
            "note": "Run kubectl and helm with sandbox_k8s; its kubeconfig stays in Ducky's data folder.",
        })
    }

    /// A cluster that was in the machine before this call (a Ducky restart, a stopped machine):
    /// its nodes started, closed to the home network, held to their shares and Ready. Nothing of it
    /// is ever deleted here; when one step fails all its nodes are stopped, never left running.
    async fn adopt(&self, cluster: &str, owner: &OwnerKey, tools: &kind::Tools, nodes: &[String]) -> Value {
        if let Err(why) = self.bring_back(cluster, tools, nodes).await {
            self.stop_nodes(nodes).await.ok();
            return json!({"ok": false, "error": format!("The cluster {cluster} couldn't {why}, so Ducky stopped it. Its data is kept.")});
        }
        self.keep_owner(cluster, owner, false).await;
        let mut answer = Self::started_answer(cluster, nodes.len() as u32);
        answer["adopted"] = json!(true);
        answer
    }

    async fn bring_back(&self, cluster: &str, tools: &kind::Tools, nodes: &[String]) -> Result<(), String> {
        if nodes.is_empty() {
            return Err("start (none of its nodes is there)".into());
        }
        self.hold(nodes, true).await?;
        // Written again each time: the API's port may have changed, and the file may be gone. After
        // the start, as kind reads it out of the running control plane.
        let kubeconfig = self.kubeconfig(cluster);
        let had = tokio::fs::metadata(&kubeconfig).await.is_ok_and(|meta| meta.is_file());
        let _ = tokio::fs::create_dir_all(&self.kube_dir).await;
        let args: Vec<String> = vec!["export".into(), "kubeconfig".into(), "--name".into(), cluster.into(), "--kubeconfig".into(), kubeconfig.to_string_lossy().into_owned()];
        if let (Err(error), false) = (self.host.tool(&tools.kind, &args, kind::COMMAND_TIMEOUT_SECS).await, had) {
            return Err(format!("get its kubeconfig ({error})"));
        }
        let wait: Vec<String> = ["wait", "--for=condition=Ready", "node", "--all", "--timeout=120s", "--kubeconfig"].into_iter().map(String::from).chain([kubeconfig.to_string_lossy().into_owned()]).collect();
        let started = Instant::now();
        while let Err(error) = self.host.tool(&tools.kubectl, &wait, CREATE_SECONDS).await {
            if started.elapsed() >= READY_WAIT {
                return Err(format!("get its nodes Ready ({error})"));
            }
            tokio::time::sleep(READY_LOOK).await;
        }
        Ok(())
    }

    /// `podman stop` on each of `nodes`, the control plane last; Err is the first that failed, the
    /// others are stopped all the same.
    async fn stop_nodes(&self, nodes: &[String]) -> Result<(), String> {
        let mut done = Ok(());
        for node in nodes.iter().rev() {
            done = done.and(self.stop_node(node).await.map_err(|why| format!("{node}: {why}")));
        }
        done
    }

    /// `podman stop` on `node`, again while it is still dying ([`STOP_TRIES`]).
    async fn stop_node(&self, node: &str) -> Result<(), String> {
        for _ in 1..STOP_TRIES {
            match self.host.node("stop", node).await {
                Err(why) if why.contains(STILL_DYING) => tokio::time::sleep(READY_LOOK).await,
                said => return said,
            }
        }
        self.host.node("stop", node).await
    }

    /// First use after a restart: this sandbox's cluster adopted (nodes running) before a command.
    /// A kubeconfig whose cluster is gone is Ducky's own leftover: removed, and there is none.
    async fn wake(&self, owner: &OwnerKey, cluster: &str, tools: &kind::Tools) -> Result<(), Value> {
        if self.registry().contains_key(cluster) {
            return Ok(());
        }
        let (existing, there) = self.listed(tools).await.map_err(|error| json!({"ok": false, "error": format!("Ducky couldn't list the machine's clusters ({error}).")}))?;
        if !existing.iter().any(|n| n == cluster) {
            let _ = tokio::fs::remove_file(self.kubeconfig(cluster)).await;
            let _ = tokio::fs::remove_file(self.kube_dir.join(format!("{cluster}.kind.yaml"))).await;
            let _ = tokio::fs::remove_file(self.owner_file(cluster)).await;
            return Err(json!({"ok": false, "error": NO_CLUSTER}));
        }
        let nodes = nodes_of(&there, cluster);
        // The machine's memory, not the person's budget: a cluster that is there can always be
        // brought up to be emptied and removed.
        match self.take_slot(cluster, owner, nodes.len() as u32, u64::from(MEMORY_MB), &there) {
            Some(Ok(())) => {}
            Some(Err(error)) => return Err(json!({"ok": false, "refused": true, "error": error})),
            None => return Ok(()),
        }
        let answer = self.adopt(cluster, owner, tools, &nodes).await;
        if answer["ok"] == true {
            self.cluster_started();
            Ok(())
        } else {
            self.registry().remove(cluster);
            Err(answer)
        }
    }

    /// After a cluster is deleted, or before a create retries: the `kind` network goes when no
    /// other Ducky cluster is in the machine, which ends its DNS (aardvark-dns) and frees port 53
    /// on its address. Kind makes the network again on the next create. With another cluster
    /// running the shared network is never touched; when the clusters can't be listed, neither.
    async fn clear_kind_network(&self, except: &str, tools: &kind::Tools) {
        let Ok(existing) = self.existing(tools).await else { return };
        if existing.iter().any(|name| name.starts_with("ducky-") && name != except) {
            return;
        }
        let _ = self.host.network_rm(KIND_NETWORK).await;
    }

    /// Makes a cluster that wasn't in the machine before this call; a failure deletes only
    /// what this call made.
    async fn create_cluster(&self, cluster: &str, owner: &OwnerKey, tools: &kind::Tools, chosen: &Config) -> Value {
        let (kubeconfig, config) = (self.kubeconfig(cluster), self.kube_dir.join(format!("{cluster}.kind.yaml")));
        if let Err(error) = tokio::fs::create_dir_all(&self.kube_dir).await.and(tokio::fs::write(&config, kind_config(chosen)).await) {
            return json!({"ok": false, "error": format!("could not write the cluster config: {error}")});
        }
        let args: Vec<String> = ["create", "cluster", "--name", cluster, "--wait", "120s"]
            .into_iter()
            .map(String::from)
            .chain(["--config".into(), config.to_string_lossy().into_owned(), "--kubeconfig".into(), kubeconfig.to_string_lossy().into_owned()])
            .collect();
        let mut made = self.host.tool(&tools.kind, &args, FIRST_CREATE_SECONDS).await;
        if made.as_ref().is_err_and(|error| stale_dns(error)) {
            // A cluster deleted a moment ago left the network's DNS on port 53: this call's own
            // half cluster goes, then the stale network (only with no other cluster), then one retry.
            let _ = self.host.tool(&tools.kind, &delete_args(cluster, &kubeconfig), DELETE_SECONDS).await;
            self.clear_kind_network(cluster, tools).await;
            made = self.host.tool(&tools.kind, &args, FIRST_CREATE_SECONDS).await;
        }
        let failed = match made {
            Err(error) => Some(format!("Starting the cluster failed: {error}")),
            Ok(_) => self.hold_new(cluster, chosen.nodes).await.err().map(|why| format!("The new cluster couldn't {why}, so Ducky removed it.")),
        };
        if let Some(error) = failed {
            // The name wasn't in the machine before this call (`start_cluster` adopts it then).
            let _ = self.host.tool(&tools.kind, &delete_args(cluster, &kubeconfig), DELETE_SECONDS).await;
            let _ = tokio::fs::remove_file(&kubeconfig).await;
            let _ = tokio::fs::remove_file(&config).await;
            return json!({"ok": false, "error": error});
        }
        self.keep_owner(cluster, owner, false).await;
        Self::started_answer(cluster, chosen.nodes)
    }

    /// [`Self::hold`] for the cluster kind just made. Every node it was asked for has to be found:
    /// one that isn't would run open and without a limit.
    async fn hold_new(&self, cluster: &str, nodes: u32) -> Result<(), String> {
        let there = nodes_of(&kind_nodes(&self.host.shell(true, KIND_NODES).await.map_err(|why| format!("list its nodes ({why})"))?), cluster);
        if there.len() != nodes as usize {
            return Err(format!("find all its nodes ({} of {nodes})", there.len()));
        }
        self.hold(&there, false).await
    }

    /// `sandbox_k8s(command)`: one checked kubectl or helm command against this sandbox's own
    /// cluster, with Ducky's kubeconfig, files only from `sandbox`, 120 s at most.
    pub async fn command(&self, owner: &OwnerKey, line: &str, sandbox: &Path) -> Value {
        let refuse = |error: String| json!({"ok": false, "refused": true, "error": error});
        let (argv, links) = match kind::check_command(line, sandbox).and_then(|argv| kind::links_given(&argv, sandbox).map(|links| (argv, links))) {
            Ok(checked) => checked,
            Err(error) => return refuse(error),
        };
        for link in links {
            if self.host.leads_home(&link).await {
                return refuse(format!("{link} leads to this PC or the home network; only public addresses are fetched here"));
            }
        }
        // What a public server then sends them on to is checked on the way out.
        super::tool_door::for_an_agent(self.run_kept(owner, argv, true)).await
    }

    /// [`Self::command`] for a person's own click on a release: they may delete the data it keeps.
    pub async fn clicked(&self, owner: &OwnerKey, line: &str, sandbox: &Path) -> Value {
        match kind::check_command(line, sandbox) {
            Ok(argv) => self.run_argv(owner, argv).await,
            Err(error) => json!({"ok": false, "refused": true, "error": error}),
        }
    }

    /// One kubectl or helm `argv` already checked (by `kind::check_command`, or built by the
    /// Sandbox tab for a person's click) against `owner`'s own cluster and kubeconfig only.
    /// Under a network rule a cluster that runs may only be looked at, and one that doesn't is
    /// not woken for that; deleting stays possible, as claims must go before the cluster can. The
    /// same goes for a cluster that was stopped: only deleting starts it, and it is stopped again
    /// afterwards. With a list of allowed images the images a command brings are asked first.
    pub(crate) async fn run_argv(&self, owner: &OwnerKey, argv: Vec<String>) -> Value {
        self.run_kept(owner, argv, false).await
    }

    /// [`Self::run_argv`]; with `keep` (an agent's command) nothing runs that would delete kept data.
    async fn run_kept(&self, owner: &OwnerKey, argv: Vec<String>, keep: bool) -> Value {
        let cluster = cluster_name(owner);
        if !self.owns(owner, &cluster).await {
            return json!({"ok": false, "error": NO_CLUSTER});
        }
        let running = self.is_up() && self.registry().contains_key(&cluster);
        if !kind::only_removes(&argv) && !(running && kind::only_looks(&argv)) {
            if let Some(refused) = self.network_refusal(owner, &cluster).await {
                return refused;
            }
        }
        let halted = self.halted(&cluster).await;
        if halted && !kind::only_removes(&argv) {
            return json!({"ok": false, "refused": true, "error": HALTED});
        }
        let tools = match self.ready_tools().await {
            Ok(tools) => tools,
            Err(answer) => return answer,
        };
        if let Err(answer) = self.wake(owner, &cluster, &tools).await {
            return answer;
        }
        if let Err(error) = self.images_allowed(owner, &cluster, &tools, &argv).await {
            return json!({"ok": false, "refused": true, "error": error});
        }
        if keep {
            if let Err(error) = self.data_stays(&cluster, &tools, &argv).await {
                return json!({"ok": false, "refused": true, "error": error});
            }
        }
        let mut answer = match kind::delete_of_files(&argv) {
            Some((look, rest)) => self.delete_files(&cluster, &tools, look, rest).await,
            None => self.answer_of(&cluster, &tools, argv).await,
        };
        if halted && self.halt_cluster(owner).await["ok"] == true {
            answer["note"] = json!(answer["note"].as_str().map_or_else(|| HALTED_AGAIN.to_string(), |note| format!("{note} {HALTED_AGAIN}")));
        }
        answer
    }

    /// Err when `argv` would delete a volume claim, a volume or a namespace on its way: a forced
    /// apply, a release that goes or no longer holds it, a hook that makes it again; or when it
    /// brings what makes Kubernetes delete one later. What can't be read is refused too.
    async fn data_stays(&self, cluster: &str, tools: &kind::Tools, argv: &[String]) -> Result<(), String> {
        let unread = |why: String| format!("Whether this would delete kept data couldn't be read, so nothing ran: {why}");
        let gone = |kept: Vec<String>| match kept.is_empty() {
            true => Ok(()),
            false => Err(format!("Nothing ran: this would delete kept data ({}). A person does that from the Sandbox tab.", kept.join(", "))),
        };
        let later = |found: Vec<String>| match found.is_empty() {
            true => Ok(()),
            false => Err(format!("Nothing ran: Kubernetes would delete kept data by itself later ({}). Take that out and run it again; a person deletes kept data from the Sandbox tab.", found.join(", "))),
        };
        if let Some(look) = kind::files_read(argv) {
            let held = self.run_tool(cluster, tools, look).await.and_then(|said| kube_check::objects(&said)).map_err(unread)?;
            later(kube_check::deletes_later(held))?;
        }
        if kind::is_forced_apply(argv) {
            let look = kind::shown_first(argv).ok_or_else(|| unread("the command names no file".into()))?;
            let (_, kept) = self.run_tool(cluster, tools, look).await.and_then(|said| kube_check::without_kept(&said)).map_err(unread)?;
            return if kept.is_empty() { Ok(()) } else { Err(format!("Nothing ran: --force may delete and make again what the files hold, and they hold kept data ({}). Apply them without --force.", kept.join(", "))) };
        }
        if argv[0] != "helm" {
            return Ok(());
        }
        let forced = kind::is_forced_helm(argv);
        let ask = |what: &str, name: &str, more: &[String]| ["helm", "get", what, name].map(String::from).into_iter().chain(more.iter().cloned()).collect::<Vec<_>>();
        match argv[1].as_str() {
            verb @ ("install" | "upgrade") => {
                // Helm itself says which release is meant and what it would hold.
                let look = kind::shown_first(argv).ok_or_else(|| unread("the command names no chart".into()))?;
                let said = match self.run_tool(cluster, tools, look.clone()).await {
                    // The cluster can't be asked about a kind that the chart itself brings.
                    Err(_) if verb == "install" => {
                        let look = look.into_iter().map(|word| if word == "--dry-run=server" { "--dry-run=client".into() } else { word }).collect();
                        self.run_tool(cluster, tools, look).await
                    }
                    said => said,
                };
                let next = said.and_then(|said| kube_check::next_release(&said)).map_err(unread)?;
                later(next.later)?;
                let has = if verb == "install" {
                    None
                } else {
                    match self.run_tool(cluster, tools, ask("manifest", &next.name, &["--namespace".into(), next.space.clone()])).await {
                        Ok(text) => Some(kube_check::kept_in_manifest(&text, &next.space, false).map_err(unread)?),
                        // `upgrade --install` of a new release.
                        Err(why) if why.contains("release: not found") => None,
                        Err(why) => return Err(unread(why)),
                    }
                };
                let new = has.is_none();
                let has = has.unwrap_or_default();
                // These go only when they are there from before.
                let mut older = if new { next.made } else { Default::default() };
                if kind::may_drop_adopted(argv) {
                    older.extend(next.kept.iter().filter(|one| !has.contains(*one)).cloned());
                }
                let mut goes: Vec<String> = has.into_iter().filter(|one| forced || !next.kept.contains(one)).collect();
                if !new {
                    goes.extend(next.remade);
                }
                for one in older {
                    if self.is_there(cluster, tools, &one).await.map_err(unread)? {
                        goes.push(one);
                    }
                }
                gone(goes)
            }
            verb @ ("uninstall" | "rollback") => {
                let (mut names, space) = kind::helm_releases(argv);
                let back_to = if verb == "rollback" && names.len() > 1 { names.drain(1..).next() } else { None };
                if names.is_empty() {
                    return Err(unread("the command names no release".into()));
                }
                let events: &[&str] = if verb == "rollback" { &["pre-rollback", "post-rollback"] } else { &["pre-delete", "post-delete"] };
                let mut goes = Vec::new();
                for name in &names {
                    let text = self.run_tool(cluster, tools, ask("manifest", name, &space)).await.map_err(unread)?;
                    let mut has = kube_check::kept_in_manifest(&text, "", verb == "uninstall").map_err(unread)?;
                    let mut then = space.clone();
                    if verb == "rollback" && !has.is_empty() && !forced {
                        let revision = back_to.clone().filter(|revision| revision != "0").ok_or("Nothing ran: this release holds kept data, so say which revision to go back to, for example: helm rollback web 2")?;
                        then.extend(["--revision".into(), revision]);
                        let old = self.run_tool(cluster, tools, ask("manifest", name, &then)).await.map_err(unread)?;
                        let stays = kube_check::kept_in_manifest(&old, "", false).map_err(unread)?;
                        has.retain(|one| !stays.contains(one));
                    } else if let ("rollback", Some(revision)) = (verb, back_to.clone().filter(|revision| revision != "0")) {
                        then.extend(["--revision".into(), revision]);
                    }
                    let hooks = self.run_tool(cluster, tools, ask("hooks", name, &then)).await.map_err(unread)?;
                    goes.extend(has);
                    goes.extend(kube_check::kept_in_hooks(&hooks, "", events).map_err(unread)?);
                }
                gone(goes)
            }
            _ => Ok(()),
        }
    }

    /// Whether the cluster holds `one` (`PersistentVolumeClaim shop/data`, `Namespace shop`).
    async fn is_there(&self, cluster: &str, tools: &kind::Tools, one: &str) -> Result<bool, String> {
        let (kind, name) = one.split_once(' ').unwrap_or((one, ""));
        let (space, name) = name.split_once('/').unwrap_or(("", name));
        let mut argv = ["kubectl", "get", "-o", "name", "--ignore-not-found"].map(String::from).to_vec();
        if !space.is_empty() {
            argv.push(format!("--namespace={space}"));
        }
        // The name comes from a chart: after `--` it can't be a flag.
        argv.extend(["--", kind, name].map(String::from));
        Ok(!self.run_tool(cluster, tools, argv).await?.trim().is_empty())
    }

    async fn answer_of(&self, cluster: &str, tools: &kind::Tools, argv: Vec<String>) -> Value {
        match self.run_tool(cluster, tools, argv).await {
            Ok(out) => json!({"ok": true, "output": out}),
            Err(error) => json!({"ok": false, "error": error}),
        }
    }

    /// A delete by file: `look` shows what the files hold, and `rest` deletes it but for the volume
    /// claims, volumes and namespaces, which only a person deletes. What was looked at is what is
    /// deleted, whatever the file says a moment later.
    async fn delete_files(&self, cluster: &str, tools: &kind::Tools, look: Vec<String>, mut rest: Vec<String>) -> Value {
        let refuse = |error: String| json!({"ok": false, "refused": true, "error": error});
        let (goes, kept) = match self.run_tool(cluster, tools, look).await.and_then(|said| kube_check::without_kept(&said)) {
            Ok(split) => split,
            Err(why) => return refuse(format!("What these files hold couldn't be read, so nothing was deleted: {why}")),
        };
        let note = (!kept.is_empty()).then(|| format!("Kept: {}. Deleting it would delete kept data; a person does that from the Sandbox tab.", kept.join(", ")));
        if goes.is_empty() {
            return refuse(format!("Nothing was deleted. {}", note.unwrap_or_else(|| "The files name nothing to delete.".into())));
        }
        let folder = self.kube_dir.join("delete");
        let file = folder.join(format!("{}.json", crate::api::uuid4()));
        let list = json!({"apiVersion": "v1", "kind": "List", "items": goes}).to_string();
        if let Err(error) = tokio::fs::create_dir_all(&folder).await.and(tokio::fs::write(&file, list).await) {
            return refuse(format!("The delete could not be handed to kubectl: {error}"));
        }
        rest.splice(2..2, ["-f".to_string(), file.to_string_lossy().into_owned()]);
        let mut answer = self.answer_of(cluster, tools, rest).await;
        let _ = tokio::fs::remove_file(&file).await;
        if let Some(note) = note {
            answer["kept"] = json!(kept);
            answer["note"] = json!(note);
        }
        answer
    }

    /// `argv` with `cluster`'s kubeconfig; Ok(stdout).
    async fn run_tool(&self, cluster: &str, tools: &kind::Tools, argv: Vec<String>) -> Result<String, String> {
        let exe = if argv[0] == "kubectl" { &tools.kubectl } else { &tools.helm };
        for folder in kind::made_folders(&argv) {
            // One that can't be made is told by helm itself.
            let _ = tokio::fs::create_dir_all(folder).await;
        }
        self.host.tool(exe, &kind::with_kubeconfig(argv, &self.kubeconfig(cluster))[1..], kind::COMMAND_TIMEOUT_SECS).await
    }

    /// The project's list of allowed images for what `argv` brings into the cluster, whose nodes
    /// fetch images by themselves. Err refuses the whole command: an image that isn't listed, or
    /// images that can't be read. Without a list nothing is asked.
    async fn images_allowed(&self, owner: &OwnerKey, cluster: &str, tools: &kind::Tools, argv: &[String]) -> Result<(), String> {
        let Some(look) = kind::shown_first(argv) else { return Ok(()) };
        if !self.host.has_image_list(owner).await {
            return Ok(());
        }
        let chart = look[0] == "helm";
        let shown = self.run_tool(cluster, tools, look).await;
        let images = shown
            .and_then(|said| if chart { kube_check::images_of_release(&said) } else { kube_check::images_of_objects(&said) })
            .map_err(|why| format!("This project runs listed images only, and the images of this command couldn't be read, so nothing ran: {why}"))?;
        let mut refused = Vec::new();
        for image in images {
            refused.extend(self.host.listed(owner, &image).await.err());
        }
        if refused.is_empty() { Ok(()) } else { Err(refused.join(" ")) }
    }

    /// `sandbox_kube_overview`: the workloads of `chat`'s cluster, their pods and each pod's
    /// containers. Reads only: a chat with no cluster answers `state: "none"`, a stopped machine
    /// or cluster `state: "stopped"` (so does one from before a restart, until it is used), one
    /// still being made `state: "starting"`, each with no workloads, and nothing is started or
    /// woken.
    pub async fn overview(&self, chat: &str) -> Value {
        // ponytail: one cluster per sandbox and the tab names no sandbox: the chat's first one.
        let up = self.registry().iter().find(|(_, owner)| owner.chat == chat).map(|(name, _)| name.clone());
        let Some(cluster) = up else {
            let kept = self.kept_owners().into_iter().find(|(_, owner)| owner.chat == chat).map(|(name, _)| name);
            return json!({"ok": true, "state": if kept.is_some() { "stopped" } else { "none" }, "cluster": kept, "workloads": [], "claims": []});
        };
        let tools = self.tools.lock().unwrap_or_else(|poison| poison.into_inner()).clone().filter(|_| self.is_up());
        let Some(tools) = tools else {
            return json!({"ok": true, "state": "stopped", "cluster": cluster, "workloads": [], "claims": []});
        };
        let kubeconfig = self.kubeconfig(&cluster);
        // Not written yet: kubectl's answer was "GetFileAttributesEx C:\...: cannot find the file".
        if !tokio::fs::try_exists(&kubeconfig).await.unwrap_or(true) {
            return json!({"ok": true, "state": "starting", "cluster": cluster, "workloads": [], "claims": []});
        }
        let kubeconfig = kubeconfig.to_string_lossy().into_owned();
        let get = |what: &str| -> Vec<String> { ["get", what, "-A", "-o", "json", "--kubeconfig", kubeconfig.as_str()].map(String::from).into() };
        let pods = match self.host.tool(&tools.kubectl, &get("pods"), kind::COMMAND_TIMEOUT_SECS).await {
            Ok(pods) => pods,
            Err(error) => return json!({"ok": false, "state": "unreachable", "cluster": cluster, "workloads": [], "claims": [], "error": error}),
        };
        // The rest only adds detail: without it the pods still show. One call for the three kinds:
        // each kubectl call takes seconds on a slow VM.
        let objects = self.host.tool(&tools.kubectl, &get("deployments,services,nodes"), kind::COMMAND_TIMEOUT_SECS).await;
        let events = self.host.tool(&tools.kubectl, &get("events"), kind::COMMAND_TIMEOUT_SECS).await.unwrap_or_default();
        let claims = self.host.tool(&tools.kubectl, &get("pvc"), kind::COMMAND_TIMEOUT_SECS).await.unwrap_or_default();
        let mut out = overview_from(&pods, &events, &claims, objects.as_deref().unwrap_or_default());
        out["cluster"] = json!(cluster);
        if let Err(error) = objects {
            // Said, so an empty list is never read as "no services".
            out["objects_error"] = json!(error);
        }
        out
    }

    /// `sandbox_k8s_load(tag)`: this chat's built image into its cluster, through a temp
    /// archive outside every sandbox that is deleted afterwards. Without `--nodes` kind loads it
    /// into every node of the cluster.
    pub async fn load_image(&self, owner: &OwnerKey, tag: &str) -> Value {
        let image = match image_for(owner, tag) {
            Ok(image) => image,
            Err(error) => return json!({"ok": false, "refused": true, "error": error}),
        };
        let cluster = cluster_name(owner);
        if !self.owns(owner, &cluster).await {
            return json!({"ok": false, "error": NO_CLUSTER});
        }
        if let Some(refused) = self.network_refusal(owner, &cluster).await {
            return refused;
        }
        if self.halted(&cluster).await {
            return json!({"ok": false, "refused": true, "error": HALTED});
        }
        let tools = match self.ready_tools().await {
            Ok(tools) => tools,
            Err(answer) => return answer,
        };
        if let Err(answer) = self.wake(owner, &cluster, &tools).await {
            return answer;
        }
        let folder = self.kube_dir.join("load");
        let archive = folder.join(format!("{cluster}-{}.tar", crate::api::uuid4()));
        let _ = tokio::fs::create_dir_all(&folder).await;
        let done = match self.host.save_image(&image, &archive).await {
            Ok(()) => {
                let args: Vec<String> = vec!["load".into(), "image-archive".into(), archive.to_string_lossy().into_owned(), "--name".into(), cluster.clone()];
                self.host.tool(&tools.kind, &args, LOAD_SECONDS).await.map(|_| ())
            }
            Err(error) => Err(error),
        };
        let _ = tokio::fs::remove_file(&archive).await;
        match done {
            Ok(()) => json!({"ok": true, "image": image, "cluster_image": cluster_image(&image), "cluster": cluster}),
            Err(error) => json!({"ok": false, "error": format!("Loading {image} failed: {error}")}),
        }
    }

    /// Stop for later: this sandbox's node containers are stopped, its record and kubeconfig stay,
    /// and [`Self::start_cluster`] brings the same pods back (measured with two nodes: same pods,
    /// same port, Ready in 13 s). Deletes nothing, so claims don't matter here; a bare pod with
    /// `restart: Never` doesn't run again. Allowed under a network rule.
    pub async fn halt_cluster(&self, owner: &OwnerKey) -> Value {
        let cluster = cluster_name(owner);
        let failed = |error: String| json!({"ok": false, "error": error});
        let done = |already: bool| json!({"ok": true, "stopped": cluster, "already": already, "explain": HALT_EXPLAINED});
        if !self.owns(owner, &cluster).await {
            return failed(NO_CLUSTER.into());
        }
        if self.halted(&cluster).await {
            return done(true);
        }
        if let Err(answer) = self.ready_tools().await {
            return answer;
        }
        // Not in the middle of a start: that one is up (or gone) first.
        let _turn = match self.start_turn().await {
            Ok(turn) => turn,
            Err(why) => return failed(why),
        };
        let nodes = match self.host.shell(true, KIND_NODES).await {
            Ok(said) => nodes_of(&kind_nodes(&said), &cluster),
            Err(why) => return failed(format!("Ducky couldn't list the cluster's nodes ({why}), so it stopped none.")),
        };
        if nodes.is_empty() {
            return failed(NO_CLUSTER.into());
        }
        if let Err(why) = self.stop_nodes(&nodes).await {
            return failed(format!("The cluster {cluster} isn't stopped completely ({why}). Its work is kept; stop it again."));
        }
        self.keep_owner(&cluster, owner, true).await;
        if self.registry().remove(&cluster).is_some() {
            self.cluster_stopped();
        } else {
            super::super::inventory::clusters_changed();
        }
        cluster_options::cluster_ended(&cluster);
        done(false)
    }

    /// `sandbox_k8s_stop` and Remove: delete this sandbox's disposable cluster and its kubeconfig, only
    /// when it is certainly this sandbox's and holds no claims. `retained` is the owner's kept
    /// named volumes (`volumes::Volumes::list`), Err when unknown. They don't block the stop:
    /// they live in Ducky's own engine, not on this machine, and `kind delete` removes only the
    /// nodes, their anonymous volumes and volumes labelled with a node's name (kind 0.33.0,
    /// `providers/podman/provider.go` DeleteNodes).
    pub async fn stop_cluster(&self, owner: &OwnerKey, retained: Result<usize, String>) -> Value {
        let cluster = cluster_name(owner);
        let refuse = |why: String| json!({"ok": false, "refused": true, "error": why, "explain": STOP_EXPLAINED});
        if !self.owns(owner, &cluster).await {
            return refuse(format!("{NO_CLUSTER} Nothing was deleted: Ducky only deletes a cluster it knows this sandbox made."));
        }
        let kept = match retained {
            Err(why) => return refuse(format!("Ducky can't tell whether this sandbox keeps data ({why}), so the cluster stays.")),
            Ok(kept) => kept,
        };
        let tools = match self.ready_tools().await {
            Ok(tools) => tools,
            Err(answer) => return answer,
        };
        // After a restart or a stop its nodes are started first: its claims are read before
        // anything goes. One that was stopped is stopped again when it stays.
        let halted = self.halted(&cluster).await;
        if let Err(answer) = self.wake(owner, &cluster, &tools).await {
            return answer;
        }
        let kubeconfig = self.kubeconfig(&cluster);
        let claims_args: Vec<String> = ["get", "pvc", "--all-namespaces", "-o", "json", "--kubeconfig"].into_iter().map(String::from).chain([kubeconfig.to_string_lossy().into_owned()]).collect();
        // Every namespace counts here (the kept-data rule), the cluster's own too.
        let stays = match self.host.tool(&tools.kubectl, &claims_args, kind::COMMAND_TIMEOUT_SECS).await.and_then(|out| claims_from(&out, true)) {
            Err(error) => Some(format!("Ducky couldn't list the cluster's claims ({error}), so it stays.")),
            Ok(claims) => (!claims.is_empty()).then(|| {
                format!(
                    "The cluster holds {} PersistentVolumeClaim(s) with data ({}); a person deletes those from the Sandbox tab first.",
                    claims.len(),
                    claim_names(&claims)
                )
            }),
        };
        if let Some(why) = stays {
            if halted {
                self.halt_cluster(owner).await;
            }
            return refuse(why);
        }
        if let Err(error) = self.host.tool(&tools.kind, &delete_args(&cluster, &kubeconfig), DELETE_SECONDS).await {
            return json!({"ok": false, "error": format!("Deleting the cluster failed: {error}"), "explain": STOP_EXPLAINED});
        }
        let _ = tokio::fs::remove_file(&kubeconfig).await;
        let _ = tokio::fs::remove_file(self.kube_dir.join(format!("{cluster}.kind.yaml"))).await;
        let _ = tokio::fs::remove_file(self.owner_file(&cluster)).await;
        // The last cluster gone: its network (and the DNS on port 53) goes too, so a start right
        // after doesn't find aardvark-dns still bound.
        self.clear_kind_network(&cluster, &tools).await;
        if self.registry().remove(&cluster).is_some() {
            self.cluster_stopped();
        }
        let mut answer = json!({"ok": true, "deleted": cluster, "explain": STOP_EXPLAINED});
        // Its open ports close and its entry leaves the person's own kubectl settings.
        let gone = cluster.clone();
        if let Ok(Err(why)) = tokio::task::spawn_blocking(move || cluster_options::cluster_removed(&gone)).await {
            answer["kubectl_error"] = json!(why);
        }
        if kept > 0 {
            answer["kept_volumes"] = json!(kept);
            answer["note"] = json!(format!("This sandbox's {kept} named volume(s) outside the cluster are untouched."));
        }
        answer
    }
}

fn delete_args(cluster: &str, kubeconfig: &Path) -> Vec<String> {
    vec!["delete".into(), "cluster".into(), "--name".into(), cluster.into(), "--kubeconfig".into(), kubeconfig.to_string_lossy().into_owned()]
}
impl ClusterMachine<RealHost> {
    /// `podman <args>` on the cluster machine, for a caller that runs it on its own thread.
    /// None while the machine is down: this starts nothing.
    pub fn podman_command(&self, args: &[&str]) -> Option<std::process::Command> {
        if !self.is_up() {
            return None;
        }
        let args: Vec<String> = args.iter().map(|a| (*a).to_string()).collect();
        let mut command;
        match self.host.driver().ok()? {
            Driver::Podman { exe, env } => {
                command = std::process::Command::new(exe);
                command.args(args).envs(container_env(&env, &self.host.connection()));
            }
            Driver::Lima { limactl, home } => {
                command = std::process::Command::new(limactl);
                command.args(lima_shell_args(LIMA_INSTANCE, true, &guest_podman(&args))).env("LIMA_HOME", home);
            }
        }
        Some(command)
    }
}

/// Ducky's one cluster machine.
pub static MACHINE: LazyLock<ClusterMachine<RealHost>> = LazyLock::new(|| ClusterMachine::new(RealHost::new()));
static WATCHING: AtomicBool = AtomicBool::new(false);

/// Before the sandbox VM's disk is swapped or resized on Windows. WSL keeps a stopped distro's
/// disk open while any other one runs, and this one of `running` is Ducky's own: it is switched
/// off here, never named to the person as one of theirs. Err: a cluster is at work in it, so
/// nothing may be stopped. Any other trouble is left to the swap itself. Blocks.
pub fn make_way(running: &[String]) -> Result<(), String> {
    if !own_machine_runs(kept_name(&data_dir()).as_deref(), running) {
        return Ok(());
    }
    way_made(super::block_on(|| MACHINE.make_way()).unwrap_or_else(Answer::Failed))
}

fn own_machine_runs(name: Option<&str>, running: &[String]) -> bool {
    let own = name.map(|name| format!("podman-{name}"));
    own.is_some_and(|own| running.iter().any(|distro| distro.eq_ignore_ascii_case(&own)))
}

fn way_made(answer: Answer) -> Result<(), String> {
    match answer {
        Answer::Stopped => Ok(()),
        Answer::Kept(why) if why == CLUSTER_RUNS => {
            Err("a Kubernetes cluster runs in Ducky, and Windows keeps the Linux VM's disk open beside it. Stop the cluster on the Sandbox tab's Clusters page, then try again.".into())
        }
        Answer::Kept(why) | Answer::Failed(why) => {
            tracing::warn!(target: "sandbox_vm", %why, "the cluster machine stays on beside a change of the VM's disk");
            Ok(())
        }
    }
}

/// This install's clusters for the inventory (`inventory::ClusterList`): starts nothing.
pub fn list() -> Vec<(String, OwnerKey, bool)> {
    MACHINE.clusters()
}

/// How often the idle watch looks.
pub const IDLE_LOOK: Duration = Duration::from_secs(60);

/// Once per run, when the machine first comes up: look every [`IDLE_LOOK`] and stop it once
/// it has sat [`IDLE_STOP`] with no cluster. A thread and runtime of its own: cluster starts
/// run on short-lived runtimes (`vm::block_on`), and a task spawned there died with them.
#[allow(clippy::disallowed_methods)] // the runtime is on its own thread
fn watch_idle() {
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let started = std::thread::Builder::new().name("sandbox-k8s-idle".into()).spawn(|| {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
            WATCHING.store(false, Ordering::SeqCst);
            return;
        };
        runtime.block_on(async {
            loop {
                tokio::time::sleep(IDLE_LOOK).await;
                MACHINE.stop_if_idle(Instant::now()).await;
            }
        });
    });
    if started.is_err() {
        WATCHING.store(false, Ordering::SeqCst);
    }
}

/// This module's code without its tests, for the tests that read it.
#[cfg(test)]
pub(super) const SOURCE: &str = concat!(
    include_str!("cluster/config.rs"),
    include_str!("cluster/guest.rs"),
    include_str!("cluster/overview.rs"),
    include_str!("cluster/host.rs"),
    include_str!("cluster.rs")
);

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests;
