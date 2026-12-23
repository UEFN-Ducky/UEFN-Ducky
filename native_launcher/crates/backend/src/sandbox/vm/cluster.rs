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

use super::super::runtimes::{self, Arch, Os, Target};
use super::super::wsl;
use super::at_close::Answer;
use super::contracts::{Budget, OwnerKey};
use super::{kind, rootless};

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
/// Its CPUs follow the sandbox VM's test override ([`super::macos::CPU_OVERRIDE_ENV`], 1 to
/// [`CPUS`]): GitHub's Intel Macs boot a `vz` guest only with one CPU (Lima's own CI), and the
/// cluster VM with two never came up there or ran kubeadm too slowly to answer one write.
pub fn lima_create_args(instance: &str) -> Vec<String> {
    lima_create_args_with(instance, std::env::var(super::macos::CPU_OVERRIDE_ENV).ok().as_deref())
}

/// [`lima_create_args`] with the override given.
pub fn lima_create_args_with(instance: &str, cpu_override: Option<&str>) -> Vec<String> {
    let cpus = cpu_override.and_then(|value| value.trim().parse::<u32>().ok()).filter(|count| (1..=CPUS).contains(count)).unwrap_or(CPUS);
    vec![
        "start".into(),
        "--tty=false".into(),
        format!("--name={instance}"),
        format!("--vm-type={}", super::macos::vm_type()),
        format!("--cpus={cpus}"),
        format!("--memory={}", MEMORY_MB / 1024),
        format!("--disk={DISK_GB}"),
        "--mount-none".into(),
        "template:podman".into(),
    ]
}

// ---- the Mac's cluster VM: kind, kubectl and helm run inside it, as root ----
//
// The Mac has no Podman client, and the VM has no mounts, so nothing on the Mac can reach the
// VM's Podman the way kind's provider wants. Instead every tool runs inside `ducky-k8s`
// (`limactl shell … sudo`) against the rootful Podman of the VM's own template, and files cross
// with `limactl copy` (ssh), never a mount: a kind config or image archive in, a kubeconfig out.

/// Root's folder in the Mac's cluster VM: the Linux tools and every cluster's kubeconfig.
pub const GUEST_ROOT: &str = "/var/lib/ducky-k8s";
/// The guest user's staging folder for one call's files (`limactl copy` writes as that user).
pub const GUEST_STAGE: &str = "/tmp/ducky-k8s-stage";
/// What [`guest_tools_script`] prints when the three tools are in place.
pub const GUEST_TOOLS_OK: &str = "ducky-k8s-tools-ok";

fn guest_rows(arch: Arch) -> Result<Vec<&'static runtimes::Manifest>, String> {
    kind::NAMES
        .iter()
        .map(|name| kind::TOOLS.iter().find(|row| row.name == *name && row.os == Os::Linux && row.arch == arch).ok_or_else(|| format!("{name} has no Linux build for this Mac's CPU")))
        .collect()
}

fn guest_tool_path(row: &runtimes::Manifest) -> String {
    format!("{GUEST_ROOT}/tools/{}/{}", row.folder, row.check)
}

/// kind, kubectl and helm as the VM runs them: the pinned Linux builds for the Mac's CPU.
pub fn guest_tools(arch: Arch) -> Result<kind::Tools, String> {
    let rows = guest_rows(arch)?;
    Ok(kind::Tools { kind: guest_tool_path(rows[0]).into(), kubectl: guest_tool_path(rows[1]).into(), helm: guest_tool_path(rows[2]).into() })
}

/// Root script for the VM: each tool missing from [`GUEST_ROOT`] is downloaded from its pinned
/// URL, refused unless its SHA-256 is the pinned one, then unpacked; prints [`GUEST_TOOLS_OK`].
pub fn guest_tools_script(arch: Arch) -> Result<String, String> {
    let mut lines = vec!["set -e".to_string(), "umask 022".to_string()];
    for row in guest_rows(arch)? {
        let dir = wsl::quote(&format!("{GUEST_ROOT}/tools/{}", row.folder));
        let part = wsl::quote(&format!("{GUEST_ROOT}/tools/{}.part", row.folder));
        let check = wsl::quote(row.check);
        let unpack = match row.kind {
            runtimes::Kind::File => format!("install -m 755 {part}/dl {part}/{check}"),
            runtimes::Kind::Tar => format!("tar -xzf {part}/dl -C {part} && install -m 755 {part}/{}/{check} {part}/{check}", wsl::quote(row.strip)),
            runtimes::Kind::Zip => return Err(format!("{} {} is a zip; the Mac's cluster VM unpacks tarballs only", row.name, row.version)),
        };
        lines.push(format!(
            "if [ ! -x {dir}/{check} ]; then rm -rf {part}; mkdir -p {part}; curl -fsSL --retry 3 -o {part}/dl {url}; \
             echo {sum} | sha256sum -c - >/dev/null || {{ echo {bad} >&2; exit 1; }}; {unpack}; \
             rm -rf {dir}; mkdir -p {dir}; mv {part}/{check} {dir}/{check}; rm -rf {part}; fi",
            url = wsl::quote(row.url),
            sum = wsl::quote(&format!("{}  {GUEST_ROOT}/tools/{}.part/dl", row.sha256, row.folder)),
            bad = wsl::quote(&format!("{} {}: the download is not the pinned build", row.name, row.version)),
        ));
    }
    lines.push(format!("echo {GUEST_TOOLS_OK}"));
    Ok(lines.join("\n"))
}

/// `limactl shell` of `argv` in `instance`, from `/` (never the Mac's working folder), as root
/// when `root`. Lima quotes each word for the guest's shell itself.
pub fn lima_shell_args(instance: &str, root: bool, argv: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec!["shell".into(), "--workdir".into(), "/".into(), instance.into()];
    if root {
        args.push("sudo".into());
    }
    args.extend(argv.iter().cloned());
    args
}

/// One kind, kubectl or helm call as the VM runs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GuestCall {
    /// The tool and its arguments, every Mac path swapped for its place in the VM.
    pub argv: Vec<String>,
    /// (Mac file or folder, VM folder it is copied into) before the call.
    pub inputs: Vec<(PathBuf, String)>,
    /// (VM file, staged copy the guest user may read, Mac file) after a call that worked.
    pub outputs: Vec<(String, String, PathBuf)>,
    /// VM files removed after a call that worked.
    pub removes: Vec<String>,
    /// This call's staging folder in the VM.
    pub stage: String,
}

impl GuestCall {
    /// Inputs or outputs pass through [`Self::stage`], which goes after the call.
    pub fn staged(&self) -> bool {
        !self.inputs.is_empty() || !self.outputs.is_empty()
    }

    /// Root script: the call, then (only when it worked) its outputs staged for the guest user
    /// and its removals; exits with the tool's own status.
    pub fn script(&self) -> String {
        let quoted: Vec<String> = self.argv.iter().map(|word| wsl::quote(word)).collect();
        let helm = |sub: &str| wsl::quote(&format!("{GUEST_ROOT}/helm/{sub}"));
        let mut lines = vec![
            format!("mkdir -p {} {} {} {}", wsl::quote(&format!("{GUEST_ROOT}/kube")), helm("cache"), helm("config"), helm("data")),
            format!("export KIND_EXPERIMENTAL_PROVIDER=podman HELM_CACHE_HOME={} HELM_CONFIG_HOME={} HELM_DATA_HOME={}", helm("cache"), helm("config"), helm("data")),
            "cd /".to_string(),
            format!("{}; code=$?", quoted.join(" ")),
        ];
        let mut after: Vec<String> = Vec::new();
        if !self.outputs.is_empty() {
            after.push(format!("mkdir -p {}", wsl::quote(&format!("{}/out", self.stage))));
        }
        for (guest, staged, _) in &self.outputs {
            let (guest, staged) = (wsl::quote(guest), wsl::quote(staged));
            after.push(format!("cp {guest} {staged} && chown \"${{SUDO_UID:-0}}:${{SUDO_GID:-0}}\" {staged} && chmod 600 {staged}"));
        }
        for gone in &self.removes {
            after.push(format!("rm -f {}", wsl::quote(gone)));
        }
        if !after.is_empty() {
            lines.push(format!("if [ $code -eq 0 ]; then {}; fi", after.join("; ")));
        }
        lines.push("exit $code".to_string());
        lines.join("\n")
    }
}

/// `args` for `exe` (a VM path from [`guest_tools`]) as the VM runs them. A kubeconfig in
/// `kube_dir` lives in the VM ([`GUEST_ROOT`]`/kube`): kind's create and export copy it back to
/// the Mac, kind's delete removes it. Any other file in `kube_dir` (a kind config, an image
/// archive) or in `sandboxes` (a checked `-f` file, a chart) is copied in for this call only.
/// Everything else passes as given.
pub fn guest_call(exe: &Path, args: &[String], kube_dir: &Path, sandboxes: &Path, id: &str) -> GuestCall {
    let is_kind = exe.file_name().is_some_and(|name| name == "kind");
    let verb = |a: &str, b: &str| is_kind && args.len() >= 2 && args[0] == a && args[1] == b;
    let (writes, deletes) = (verb("create", "cluster") || verb("export", "kubeconfig"), verb("delete", "cluster"));
    let mut call = GuestCall { stage: format!("{GUEST_STAGE}/{id}"), ..GuestCall::default() };
    call.argv.push(exe.to_string_lossy().replace('\\', "/"));
    for arg in args {
        let (prefix, value) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with('-') => (format!("{flag}="), value),
            _ => (String::new(), arg.as_str()),
        };
        let path = Path::new(value);
        let in_kube = path.strip_prefix(kube_dir).ok().filter(|rel| !rel.as_os_str().is_empty());
        let in_sandbox = path.strip_prefix(sandboxes).ok().filter(|rel| !rel.as_os_str().is_empty());
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let mapped = if in_kube.is_some() && name.ends_with(".kubeconfig") {
            let guest = format!("{GUEST_ROOT}/kube/{name}");
            if writes {
                call.outputs.push((guest.clone(), format!("{}/out/{}", call.stage, call.outputs.len()), path.to_path_buf()));
            }
            if deletes {
                call.removes.push(guest.clone());
            }
            guest
        } else if in_kube.is_some() || in_sandbox.is_some() {
            let folder = format!("{}/in/{}", call.stage, call.inputs.len());
            call.inputs.push((path.to_path_buf(), folder.clone()));
            format!("{folder}/{name}")
        } else {
            value.to_string()
        };
        call.argv.push(format!("{prefix}{mapped}"));
    }
    call
}

/// Prints the machine's mount table, [`LISTED`], then whatever `/mnt/c` and `/Users` hold;
/// [`drives_hidden`] judges it.
pub fn drive_check_script() -> String {
    format!("cat /proc/mounts; echo {LISTED}; for d in /mnt/c /Users; do ls -A \"$d\" 2>/dev/null; done; true")
}

/// True only when the check ran to its end, `/mnt/c` and `/Users` hold nothing, and no mount
/// shows the PC ([`shows_pc`]). A failed check is not a pass.
pub fn drives_hidden(check: &Result<String, String>) -> bool {
    let Ok(said) = check else { return false };
    let Some((mounts, listed)) = said.split_once(LISTED) else { return false };
    listed.trim().is_empty() && !mounts.lines().any(shows_pc)
}

/// One `/proc/mounts` line that shows the PC: anything at `/mnt/<letter>`, a Windows drive
/// (`drvfs`, or 9p with `aname=drvfs`), or any host share (9p, virtiofs, sshfs). The one
/// exception is WSL's own read-only GPU driver share (`drivers /usr/lib/wsl/drivers 9p
/// ro,…aname=drivers;`): every WSL 2 distro has it whatever wsl.conf says, it holds driver
/// files only, and refusing it refused every cluster machine (WSL 3.0.5).
fn shows_pc(line: &str) -> bool {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [_, at, kind, opts, ..] = fields[..] else { return false };
    let drive_letter = at.strip_prefix("/mnt/").is_some_and(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_lowercase());
    let wsl_drivers = at == "/usr/lib/wsl/drivers" && kind == "9p" && opts.split(',').any(|o| o == "ro") && opts.contains("aname=drivers;");
    drive_letter || opts.contains("aname=drvfs") || (matches!(kind, "drvfs" | "9p" | "virtiofs" | "fuse.sshfs") && !wsl_drivers)
}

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
}

/// The ssh to a guest was dropped before any command ran (the guest still booting), as
/// opposed to a command that ran and failed.
fn ssh_dropped(reason: &str) -> bool {
    ["kex_exchange_identification", "Connection reset by peer", "Connection closed by remote host", "Connection refused"].iter().any(|said| reason.contains(said))
}

/// The podman network kind puts every cluster's node on: two clusters share it.
pub const KIND_NETWORK: &str = "kind";

/// A create that failed because the `kind` network's DNS (aardvark-dns) still held port 53
/// from a cluster deleted a moment before (`failed to bind udp listener on [...]:53`).
fn stale_dns(error: &str) -> bool {
    error.contains("aardvark") && error.contains(":53") && error.contains("Address already in use")
}

/// At most this many clusters run at once (the clusters' budget is 4 GB and 2 cores).
pub const MAX_CLUSTERS: usize = 2;
/// Each cluster's share of the clusters' budget.
pub const CLUSTER_SHARE: Budget = Budget { memory_mb: MEMORY_MB as u64 / MAX_CLUSTERS as u64, cpus: CPUS / MAX_CLUSTERS as u32 };
const CREATE_SECONDS: u64 = 600;
const DELETE_SECONDS: u64 = 300;
const LOAD_SECONDS: u64 = 600;
/// What a stop does, said in every stop answer.
pub const STOP_EXPLAINED: &str = "Stopping deletes this sandbox's disposable test cluster and everything in it (pods, services, claims). Built images and named volumes outside it stay.";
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

/// kind's cluster config: the API on 127.0.0.1 only, one node, nothing of the PC mounted.
pub fn kind_config() -> &'static str {
    "kind: Cluster\napiVersion: kind.x-k8s.io/v1alpha4\nnetworking:\n  apiServerAddress: \"127.0.0.1\"\nnodes:\n- role: control-plane\n"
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
            Ok(_) => return Answer::Kept("a cluster runs on it".into()),
            // Off already, or it can't say what runs in it.
            Err(why) => return Answer::Kept(format!("it does not answer ({why})")),
        }
        match self.host.stop().await {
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

    async fn keep_owner(&self, cluster: &str, owner: &OwnerKey) {
        let _ = tokio::fs::write(self.owner_file(cluster), json!({"chat": owner.chat, "sandbox": owner.sandbox}).to_string()).await;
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
        let already = || json!({"ok": true, "cluster": cluster, "already": true, "memory_mb": CLUSTER_SHARE.memory_mb, "cpus": CLUSTER_SHARE.cpus});
        if self.registry().contains_key(&cluster) {
            return already();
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
        let existing = match self.existing(&tools).await {
            Ok(existing) => existing,
            Err(error) => return json!({"ok": false, "error": format!("Ducky couldn't list the machine's clusters ({error}), so it made none.")}),
        };
        // The name is this sandbox's own (`cluster_name`): listed means it is this sandbox's.
        let adopt = existing.contains(&cluster);
        {
            let mut running = self.registry();
            if running.contains_key(&cluster) {
                return already();
            }
            // Every Ducky cluster in the machine counts, adopted or not yet.
            let others: std::collections::BTreeSet<&String> = running.keys().chain(existing.iter().filter(|n| n.starts_with("ducky-"))).filter(|n| **n != cluster).collect();
            if !adopt && others.len() >= MAX_CLUSTERS {
                let names: Vec<&str> = others.iter().map(|n| n.as_str()).collect();
                return json!({"ok": false, "refused": true, "error": format!("{MAX_CLUSTERS} clusters are already running ({}). Stop one with sandbox_k8s_stop first.", names.join(", "))});
            }
            // Held while it starts, so a third start can't race past the limit.
            running.insert(cluster.clone(), owner.clone());
        }
        let answer = if adopt { self.adopt(&cluster, owner, &tools).await } else { self.create_cluster(&cluster, owner, &tools).await };
        if answer["ok"] == true {
            self.cluster_started();
        } else {
            self.registry().remove(&cluster);
        }
        answer
    }

    /// The node held to its share; one retry. Err: it couldn't be, so it must not run.
    async fn cap(&self, cluster: &str) -> Result<(), String> {
        let node = format!("{cluster}-control-plane");
        match self.host.limit_node(&node, CLUSTER_SHARE).await {
            Ok(()) => Ok(()),
            Err(_) => self.host.limit_node(&node, CLUSTER_SHARE).await,
        }
    }

    fn started_answer(cluster: &str) -> Value {
        json!({
            "ok": true, "cluster": cluster, "api": "127.0.0.1",
            "memory_mb": CLUSTER_SHARE.memory_mb, "cpus": CLUSTER_SHARE.cpus, "memory_capped": true,
            "memory": format!("uses up to {} MB and {} core of the clusters' {MEMORY_MB} MB and {CPUS} cores", CLUSTER_SHARE.memory_mb, CLUSTER_SHARE.cpus),
            "note": "Run kubectl and helm with sandbox_k8s; its kubeconfig stays in Ducky's data folder.",
        })
    }

    /// A cluster that was in the machine before this call (a Ducky restart, a stopped machine):
    /// its node started, held to its share and Ready. Nothing of it is ever deleted here; a node
    /// that can't be capped is stopped again, never left running uncapped.
    async fn adopt(&self, cluster: &str, owner: &OwnerKey, tools: &kind::Tools) -> Value {
        let node = format!("{cluster}-control-plane");
        let kubeconfig = self.kubeconfig(cluster);
        if !tokio::fs::metadata(&kubeconfig).await.is_ok_and(|meta| meta.is_file()) {
            let _ = tokio::fs::create_dir_all(&self.kube_dir).await;
            let args: Vec<String> = vec!["export".into(), "kubeconfig".into(), "--name".into(), cluster.into(), "--kubeconfig".into(), kubeconfig.to_string_lossy().into_owned()];
            if let Err(error) = self.host.tool(&tools.kind, &args, kind::COMMAND_TIMEOUT_SECS).await {
                return json!({"ok": false, "error": format!("The cluster {cluster} is there but its kubeconfig couldn't be written: {error}")});
            }
        }
        if let Err(error) = self.host.node("start", &node).await {
            return json!({"ok": false, "error": format!("The cluster {cluster} is there but its node didn't start: {error}")});
        }
        if let Err(why) = self.cap(cluster).await {
            let _ = self.host.node("stop", &node).await;
            return json!({"ok": false, "error": format!("The cluster {cluster} couldn't be held to its memory share ({why}), so Ducky stopped it rather than run it without a limit. Its data is kept.")});
        }
        let wait: Vec<String> = ["wait", "--for=condition=Ready", "node", "--all", "--timeout=120s", "--kubeconfig"].into_iter().map(String::from).chain([kubeconfig.to_string_lossy().into_owned()]).collect();
        if let Err(error) = self.host.tool(&tools.kubectl, &wait, CREATE_SECONDS).await {
            return json!({"ok": false, "error": format!("The cluster {cluster} started but its node isn't Ready: {error}")});
        }
        self.keep_owner(cluster, owner).await;
        let mut answer = Self::started_answer(cluster);
        answer["adopted"] = json!(true);
        answer
    }

    /// First use after a restart: this sandbox's cluster adopted (node running) before a command.
    /// A kubeconfig whose cluster is gone is Ducky's own leftover: removed, and there is none.
    async fn wake(&self, owner: &OwnerKey, cluster: &str, tools: &kind::Tools) -> Result<(), Value> {
        if self.registry().contains_key(cluster) {
            return Ok(());
        }
        let existing = self.existing(tools).await.map_err(|error| json!({"ok": false, "error": format!("Ducky couldn't list the machine's clusters ({error}).")}))?;
        if !existing.iter().any(|n| n == cluster) {
            let _ = tokio::fs::remove_file(self.kubeconfig(cluster)).await;
            let _ = tokio::fs::remove_file(self.kube_dir.join(format!("{cluster}.kind.yaml"))).await;
            let _ = tokio::fs::remove_file(self.owner_file(cluster)).await;
            return Err(json!({"ok": false, "error": NO_CLUSTER}));
        }
        self.registry().insert(cluster.to_string(), owner.clone());
        let answer = self.adopt(cluster, owner, tools).await;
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
    async fn create_cluster(&self, cluster: &str, owner: &OwnerKey, tools: &kind::Tools) -> Value {
        let (kubeconfig, config) = (self.kubeconfig(cluster), self.kube_dir.join(format!("{cluster}.kind.yaml")));
        if let Err(error) = tokio::fs::create_dir_all(&self.kube_dir).await.and(tokio::fs::write(&config, kind_config()).await) {
            return json!({"ok": false, "error": format!("could not write the cluster config: {error}")});
        }
        let args: Vec<String> = ["create", "cluster", "--name", cluster, "--image", kind::NODE_IMAGE, "--wait", "120s"]
            .into_iter()
            .map(String::from)
            .chain(["--config".into(), config.to_string_lossy().into_owned(), "--kubeconfig".into(), kubeconfig.to_string_lossy().into_owned()])
            .collect();
        let mut made = self.host.tool(&tools.kind, &args, CREATE_SECONDS).await;
        if made.as_ref().is_err_and(|error| stale_dns(error)) {
            // A cluster deleted a moment ago left the network's DNS on port 53: this call's own
            // half cluster goes, then the stale network (only with no other cluster), then one retry.
            let _ = self.host.tool(&tools.kind, &delete_args(cluster, &kubeconfig), DELETE_SECONDS).await;
            self.clear_kind_network(cluster, tools).await;
            made = self.host.tool(&tools.kind, &args, CREATE_SECONDS).await;
        }
        let failed = match made {
            Err(error) => Some(format!("Starting the cluster failed: {error}")),
            Ok(_) => self.cap(cluster).await.err().map(|why| format!("The new cluster couldn't be held to its memory share ({why}), so Ducky removed it rather than run it without a limit.")),
        };
        if let Some(error) = failed {
            // The name wasn't in the machine before this call (`start_cluster` adopts it then).
            let _ = self.host.tool(&tools.kind, &delete_args(cluster, &kubeconfig), DELETE_SECONDS).await;
            let _ = tokio::fs::remove_file(&kubeconfig).await;
            let _ = tokio::fs::remove_file(&config).await;
            return json!({"ok": false, "error": error});
        }
        self.keep_owner(cluster, owner).await;
        Self::started_answer(cluster)
    }

    /// `sandbox_k8s(command)`: one checked kubectl or helm command against this sandbox's own
    /// cluster, with Ducky's kubeconfig, files only from `sandbox`, 120 s at most.
    pub async fn command(&self, owner: &OwnerKey, line: &str, sandbox: &Path) -> Value {
        match kind::check_command(line, sandbox) {
            Ok(argv) => self.run_argv(owner, argv).await,
            Err(error) => json!({"ok": false, "refused": true, "error": error}),
        }
    }

    /// One kubectl or helm `argv` already checked (by `kind::check_command`, or built by the
    /// Sandbox tab for a person's click) against `owner`'s own cluster and kubeconfig only.
    pub(crate) async fn run_argv(&self, owner: &OwnerKey, argv: Vec<String>) -> Value {
        let cluster = cluster_name(owner);
        if !self.owns(owner, &cluster).await {
            return json!({"ok": false, "error": NO_CLUSTER});
        }
        let tools = match self.ready_tools().await {
            Ok(tools) => tools,
            Err(answer) => return answer,
        };
        if let Err(answer) = self.wake(owner, &cluster, &tools).await {
            return answer;
        }
        let exe = if argv[0] == "kubectl" { tools.kubectl } else { tools.helm };
        let args = kind::with_kubeconfig(argv, &self.kubeconfig(&cluster))[1..].to_vec();
        match self.host.tool(&exe, &args, kind::COMMAND_TIMEOUT_SECS).await {
            Ok(out) => json!({"ok": true, "output": out}),
            Err(error) => json!({"ok": false, "error": error}),
        }
    }

    /// `sandbox_kube_overview`: the workloads of `chat`'s cluster, their pods and each pod's
    /// containers. Reads only: a chat with no cluster answers `state: "none"`, a stopped
    /// machine `state: "stopped"`, both with no workloads, and nothing is started or woken.
    pub async fn overview(&self, chat: &str) -> Value {
        // ponytail: one cluster per sandbox and the tab names no sandbox: the chat's first one.
        let Some(cluster) = self.registry().iter().find(|(_, owner)| owner.chat == chat).map(|(name, _)| name.clone()) else {
            return json!({"ok": true, "state": "none", "cluster": null, "workloads": [], "claims": []});
        };
        let tools = self.tools.lock().unwrap_or_else(|poison| poison.into_inner()).clone().filter(|_| self.is_up());
        let Some(tools) = tools else {
            return json!({"ok": true, "state": "stopped", "cluster": cluster, "workloads": [], "claims": []});
        };
        let kubeconfig = self.kubeconfig(&cluster).to_string_lossy().into_owned();
        let get = |what: &str| -> Vec<String> { ["get", what, "-A", "-o", "json", "--kubeconfig", kubeconfig.as_str()].map(String::from).into() };
        let pods = match self.host.tool(&tools.kubectl, &get("pods"), kind::COMMAND_TIMEOUT_SECS).await {
            Ok(pods) => pods,
            Err(error) => return json!({"ok": false, "state": "unreachable", "cluster": cluster, "workloads": [], "claims": [], "error": error}),
        };
        // Events and claims only add detail: without them the pods still show.
        let events = self.host.tool(&tools.kubectl, &get("events"), kind::COMMAND_TIMEOUT_SECS).await.unwrap_or_default();
        let claims = self.host.tool(&tools.kubectl, &get("pvc"), kind::COMMAND_TIMEOUT_SECS).await.unwrap_or_default();
        let mut out = overview_from(&pods, &events, &claims);
        out["cluster"] = json!(cluster);
        out
    }

    /// `sandbox_k8s_load(tag)`: this chat's built image into its cluster, through a temp
    /// archive outside every sandbox that is deleted afterwards.
    pub async fn load_image(&self, owner: &OwnerKey, tag: &str) -> Value {
        let image = match image_for(owner, tag) {
            Ok(image) => image,
            Err(error) => return json!({"ok": false, "refused": true, "error": error}),
        };
        let cluster = cluster_name(owner);
        if !self.owns(owner, &cluster).await {
            return json!({"ok": false, "error": NO_CLUSTER});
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

    /// `sandbox_k8s_stop`: delete this sandbox's disposable cluster and its kubeconfig, only
    /// when it is certainly this sandbox's, holds no claims and has no retained volumes.
    /// `retained` is the owner's kept named volumes (`volumes::Volumes::list`), Err when unknown.
    pub async fn stop_cluster(&self, owner: &OwnerKey, retained: Result<usize, String>) -> Value {
        let cluster = cluster_name(owner);
        let refuse = |why: String| json!({"ok": false, "refused": true, "error": why, "explain": STOP_EXPLAINED});
        if !self.owns(owner, &cluster).await {
            return refuse(format!("{NO_CLUSTER} Nothing was deleted: Ducky only deletes a cluster it knows this sandbox made."));
        }
        match retained {
            Err(why) => return refuse(format!("Ducky can't tell whether this sandbox keeps data ({why}), so the cluster stays.")),
            Ok(kept) if kept > 0 => return refuse(format!("This sandbox keeps {kept} named volume(s); the cluster stays until a person deals with them in the Sandbox tab.")),
            Ok(_) => {}
        }
        let tools = match self.ready_tools().await {
            Ok(tools) => tools,
            Err(answer) => return answer,
        };
        // After a restart the node is woken first: its claims are read before anything goes.
        if let Err(answer) = self.wake(owner, &cluster, &tools).await {
            return answer;
        }
        let kubeconfig = self.kubeconfig(&cluster);
        let claims_args: Vec<String> = ["get", "pvc", "--all-namespaces", "-o", "json", "--kubeconfig"].into_iter().map(String::from).chain([kubeconfig.to_string_lossy().into_owned()]).collect();
        // Every namespace counts here (the kept-data rule), the cluster's own too.
        match self.host.tool(&tools.kubectl, &claims_args, kind::COMMAND_TIMEOUT_SECS).await.and_then(|out| claims_from(&out, true)) {
            Err(error) => return refuse(format!("Ducky couldn't list the cluster's claims ({error}), so it stays.")),
            Ok(claims) if !claims.is_empty() => {
                return refuse(format!(
                    "The cluster holds {} PersistentVolumeClaim(s) with data ({}); a person deletes those from the Sandbox tab first.",
                    claims.len(),
                    claim_names(&claims)
                ));
            }
            Ok(_) => {}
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
        json!({"ok": true, "deleted": cluster, "explain": STOP_EXPLAINED})
    }
}

/// Namespaces the cluster runs for itself: not the chat's workloads.
const SYSTEM_NAMESPACES: [&str; 2] = ["kube-system", "local-path-storage"];
/// Recent events kept per pod, newest first.
const POD_EVENTS: usize = 5;

/// The overview from `kubectl get pods -A -o json` and `kubectl get events -A -o json`:
/// `{ok, state: "running", workloads: [{name, namespace, kind, pods: [{name, state, restarts,
/// containers: [{name, state, reason, restarts}], events: [{type, reason, message, count}]}]}]}`.
/// A pod's workload is its owner (a Deployment's ReplicaSet named without its hash), or the
/// pod itself; its state is a waiting container's reason (`CrashLoopBackOff`) before the phase.
pub fn overview_from(pods: &str, events: &str, pvcs: &str) -> Value {
    let mut out = workloads_from(pods, events);
    out["claims"] = Value::Array(claims_from(pvcs, false).unwrap_or_default());
    out
}

/// The claims in `kubectl get pvc -A -o json`: `{namespace, name, size}`, the size being the
/// requested storage (left out when unknown). `with_system` keeps the cluster's own namespaces.
/// Empty text is no claims; text that isn't that JSON is an error, never "none".
pub fn claims_from(text: &str, with_system: bool) -> Result<Vec<Value>, String> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let list: Value = serde_json::from_str(text).map_err(|error| format!("unreadable claim list: {error}"))?;
    let items = list["items"].as_array().ok_or("the claim list has no items")?;
    Ok(items
        .iter()
        .filter_map(|claim| {
            let (name, namespace) = (claim["metadata"]["name"].as_str()?, claim["metadata"]["namespace"].as_str().unwrap_or("default"));
            if !with_system && SYSTEM_NAMESPACES.contains(&namespace) {
                return None;
            }
            let mut row = json!({"namespace": namespace, "name": name});
            if let Some(size) = claim["spec"]["resources"]["requests"]["storage"].as_str() {
                row["size"] = json!(size);
            }
            Some(row)
        })
        .collect())
}

/// `ns/name` of the first five claims, then "and N more".
fn claim_names(claims: &[Value]) -> String {
    let mut names: Vec<String> = claims.iter().take(5).map(|c| format!("{}/{}", c["namespace"].as_str().unwrap_or(""), c["name"].as_str().unwrap_or(""))).collect();
    if claims.len() > 5 {
        names.push(format!("and {} more", claims.len() - 5));
    }
    names.join(", ")
}

fn workloads_from(pods: &str, events: &str) -> Value {
    let items = |text: &str| serde_json::from_str::<Value>(text).ok().and_then(|v| v["items"].as_array().cloned()).unwrap_or_default();
    let events = items(events);
    let mut workloads: BTreeMap<(String, String, String), Vec<Value>> = BTreeMap::new();
    for pod in items(pods) {
        let (name, namespace) = (pod["metadata"]["name"].as_str().unwrap_or_default(), pod["metadata"]["namespace"].as_str().unwrap_or("default"));
        if name.is_empty() || SYSTEM_NAMESPACES.contains(&namespace) {
            continue;
        }
        let statuses = pod["status"]["containerStatuses"].as_array().cloned().unwrap_or_default();
        let containers: Vec<Value> = if statuses.is_empty() {
            // Not scheduled or pulled yet: the spec's containers, all waiting.
            pod["spec"]["containers"].as_array().into_iter().flatten().map(|c| json!({"name": c["name"], "state": "waiting", "reason": null, "restarts": 0})).collect()
        } else {
            statuses
                .iter()
                .map(|s| {
                    let state = ["running", "waiting", "terminated"].into_iter().find(|k| s["state"].get(*k).is_some()).unwrap_or("unknown");
                    json!({"name": s["name"], "state": state, "reason": s["state"][state]["reason"], "restarts": s["restartCount"].as_u64().unwrap_or(0)})
                })
                .collect()
        };
        let restarts: u64 = statuses.iter().filter_map(|s| s["restartCount"].as_u64()).sum();
        let waiting = statuses.iter().find_map(|s| s["state"]["waiting"]["reason"].as_str());
        let state = waiting.or_else(|| pod["status"]["phase"].as_str()).unwrap_or("Unknown");
        let about = |e: &&Value| e["involvedObject"]["kind"] == "Pod" && e["involvedObject"]["name"] == name && e["involvedObject"]["namespace"] == namespace;
        let recent: Vec<Value> = events.iter().filter(about).rev().take(POD_EVENTS).map(|e| json!({"type": e["type"], "reason": e["reason"], "message": e["message"], "count": e["count"]})).collect();
        let owner = &pod["metadata"]["ownerReferences"][0];
        let (kind, workload) = match (owner["kind"].as_str(), owner["name"].as_str()) {
            (Some("ReplicaSet"), Some(rs)) => ("Deployment", rs.rsplit_once('-').map_or(rs, |(deployment, _)| deployment)),
            (Some(kind), Some(owner)) => (kind, owner),
            _ => ("Pod", name),
        };
        workloads
            .entry((namespace.to_string(), workload.to_string(), kind.to_string()))
            .or_default()
            .push(json!({"name": name, "state": state, "restarts": restarts, "containers": containers, "events": recent}));
    }
    let workloads: Vec<Value> = workloads.into_iter().map(|((namespace, name, kind), pods)| json!({"name": name, "namespace": namespace, "kind": kind, "pods": pods})).collect();
    json!({"ok": true, "state": "running", "workloads": workloads})
}

fn delete_args(cluster: &str, kubeconfig: &Path) -> Vec<String> {
    vec!["delete".into(), "cluster".into(), "--name".into(), cluster.into(), "--kubeconfig".into(), kubeconfig.to_string_lossy().into_owned()]
}

// ---- the real machines ----

/// Runs a program with its environment; Ok(stdout), else Err(what it said, its error lines
/// first and any Go stack trace left out: [`super::said::telling`]).
async fn run(exe: &Path, args: &[String], env: &[(String, String)], seconds: u64) -> Result<String, String> {
    let mut command = tokio::process::Command::new(exe);
    command.args(args).envs(env.iter().cloned()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let program = exe.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let shown = format!("{program} {}", args.iter().take(2).cloned().collect::<Vec<_>>().join(" "));
    match tokio::time::timeout(Duration::from_secs(seconds), command.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        Ok(Ok(out)) => {
            let said = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
            Err(format!("{shown}: {}", super::said::telling(&said, 600)))
        }
        Ok(Err(error)) => Err(format!("{shown}: {error}")),
        Err(_) => Err(format!("{shown} took longer than {seconds} s")),
    }
}

fn system32() -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into()).join("System32")
}

/// The cluster machine's private profile, apart from Ducky's own Podman machine.
pub fn data_dir() -> PathBuf {
    crate::app_data_dir().join("vm").join("k8s")
}

/// This install's cluster machine name `uefn-ducky-<id>-k8s`, made once and kept in `data`
/// (WSL distro names are global, so two installs must not share one).
#[allow(clippy::disallowed_methods)] // a small file, called from spawn_blocking or tests
pub fn machine_name(data: &Path) -> String {
    let file = data.join("machine-name");
    let valid = |name: &str| {
        name.starts_with("uefn-ducky-") && name.ends_with("-k8s") && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if let Ok(kept) = std::fs::read_to_string(&file) {
        if valid(kept.trim()) {
            return kept.trim().to_string();
        }
    }
    let id: String = crate::api::uuid4().chars().filter(char::is_ascii_hexdigit).take(8).collect::<String>().to_ascii_lowercase();
    let name = format!("uefn-ducky-{id}-k8s");
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(&file, &name);
    name
}

/// The private profile folders made under [`data_dir`] before Podman runs.
pub const PROFILE_DIRS: [&str; 4] = ["home", "data", "temp", "appdata"];

/// The variable that picks Podman's connection (S1.13).
pub const CONNECTION: &str = "CONTAINER_CONNECTION";

/// `env` for a container command (anything but `podman machine …`, `kind` through the Podman
/// provider included): it names the cluster machine, so it never acts on the person's default
/// connection or Ducky's other machine.
pub fn container_env(env: &[(String, String)], machine: &str) -> Vec<(String, String)> {
    let mut out: Vec<_> = env.iter().filter(|(key, _)| key != CONNECTION).cloned().collect();
    out.push((CONNECTION.into(), machine.into()));
    out
}

/// Podman's private environment for the cluster machine (as S1.3's recipe). APPDATA moves
/// too: Podman keeps `containers\podman-connections.json` there on Windows (S1.13).
pub fn podman_env(data: &Path, podman_bin: &Path) -> Vec<(String, String)> {
    let system = system32();
    let inherited = std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect::<Vec<_>>()).unwrap_or_default();
    let path = std::env::join_paths([podman_bin.to_path_buf(), system.join("OpenSSH"), system].into_iter().chain(inherited))
        .map(|joined| joined.to_string_lossy().into_owned())
        .unwrap_or_default();
    let at = |sub: &str| data.join(sub).to_string_lossy().into_owned();
    vec![
        ("USERPROFILE".into(), at("home")),
        ("HOME".into(), at("home")),
        ("XDG_DATA_HOME".into(), at("data")),
        ("TEMP".into(), at("temp")),
        ("TMP".into(), at("temp")),
        ("APPDATA".into(), at("appdata")),
        ("PATH".into(), path),
        super::compose::provider(),
    ]
}

async fn wsl_version() -> Option<(u32, u32, u32)> {
    let mut command = tokio::process::Command::new(system32().join("wsl.exe"));
    command.arg("--version").env("WSL_UTF8", "1").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let out = tokio::time::timeout(Duration::from_secs(30), command.output()).await.ok()?.ok()?;
    // Without WSL_UTF8 taking, wsl.exe answers UTF-16LE: dropping the NULs reads its ASCII.
    let text: Vec<u8> = out.stdout.into_iter().filter(|b| *b != 0).collect();
    parse_wsl_version(&String::from_utf8_lossy(&text))
}

#[derive(Clone)]
enum Driver {
    Podman { exe: PathBuf, env: Vec<(String, String)> },
    /// macOS and Linux.
    Lima { limactl: PathBuf, home: PathBuf },
}

/// The machine for this PC's OS.
pub struct RealHost {
    driver: Mutex<Option<Driver>>,
    name: Mutex<String>,
}

impl RealHost {
    pub fn new() -> Self {
        Self { driver: Mutex::new(None), name: Mutex::new(String::new()) }
    }

    fn driver(&self) -> Result<Driver, String> {
        self.driver.lock().unwrap_or_else(|poison| poison.into_inner()).clone().ok_or_else(|| "the cluster machine is not prepared".to_string())
    }

    async fn podman(&self, args: Vec<String>, seconds: u64) -> Result<String, String> {
        let _held = super::docker_name::held_for(&args);
        match self.driver()? {
            Driver::Podman { exe, env } if args.first().map(String::as_str) == Some("machine") => run(&exe, &args, &env, seconds).await,
            Driver::Podman { exe, env } => run(&exe, &args, &container_env(&env, &self.connection()), seconds).await,
            _ => Err("not a Podman machine".into()),
        }
    }

    async fn limactl(&self, args: Vec<String>, seconds: u64) -> Result<String, String> {
        match self.driver()? {
            Driver::Lima { limactl, home } => run(&limactl, &args, &[("LIMA_HOME".into(), home.to_string_lossy().into_owned())], seconds).await,
            _ => Err("not a Lima VM".into()),
        }
    }

    /// The rootful machine's container connection: Podman names it `<machine>-root`.
    fn connection(&self) -> String {
        format!("{}-root", self.name())
    }

    /// The environment kind, kubectl and helm run with: the cluster machine's connection, the
    /// Podman provider, and helm's folders in Ducky's data (never the person's).
    fn tool_env(&self) -> Result<Vec<(String, String)>, String> {
        let podman = match self.driver()? {
            Driver::Podman { env, .. } => container_env(&env, &self.connection()),
            Driver::Lima { .. } => return Err("the Lima cluster's tools run inside its VM (guest_call), never on the PC".into()),
        };
        let helm = crate::app_data_dir().join("k8s").join("helm");
        let mut env = rootless::kind_env(&podman);
        for (key, sub) in [("HELM_CACHE_HOME", "cache"), ("HELM_CONFIG_HOME", "config"), ("HELM_DATA_HOME", "data")] {
            env.push((key.into(), helm.join(sub).to_string_lossy().into_owned()));
        }
        Ok(env)
    }

    fn machine(&self, verb: &str) -> Vec<String> {
        vec!["machine".into(), verb.into(), self.name()]
    }

    /// `argv` in the Mac's cluster VM (as root when `root`); Ok(stdout).
    async fn in_guest(&self, root: bool, argv: &[String], seconds: u64) -> Result<String, String> {
        self.limactl(lima_shell_args(LIMA_INSTANCE, root, argv), seconds).await
    }

    /// `limactl start` of the cluster VM, made first when it isn't there. A guest that never
    /// answered (or an image download cut off) is started once more, as the sandbox VM's set-up
    /// does ([`super::macos::transient_start`]). A failed start is always stopped by force: left
    /// half started, the next start took it for a running VM and hung in its shell (walls
    /// vm-guests-22.04: one silent boot failed two clusters).
    async fn lima_up(&self) -> Result<(), String> {
        let mut again = false;
        loop {
            let (args, seconds) = if self.exists().await {
                (vec!["start".into(), "--tty=false".into(), LIMA_INSTANCE.into()], INIT_SECONDS)
            } else {
                (lima_create_args(LIMA_INSTANCE), INIT_SECONDS * 2)
            };
            let Err(error) = self.limactl(args, seconds).await else { return Ok(()) };
            let _ = self.lima_stop_force().await;
            if again || !super::macos::transient_start(&error) {
                return Err(error);
            }
            again = true;
        }
    }

    async fn lima_stop_force(&self) -> Result<(), String> {
        self.limactl(vec!["stop".into(), "--force".into(), LIMA_INSTANCE.into()], 120).await.map(|_| ())
    }

    /// After every `limactl start` of the Mac's cluster VM: the Mac's addresses blocked in the
    /// guest (no rules, no cluster: the VM is stopped again), then the Linux tools in place.
    async fn guest_ready(&self) -> Result<(), String> {
        let mut blocked = super::macos::block_host(LIMA_INSTANCE).await;
        // A guest that just booted can drop the first ssh (`kex_exchange_identification:
        // Connection reset by peer`, Mac vm-x64-cluster): that step runs once more. A guest that
        // refused the rules is never retried into passing.
        if blocked["host_blocked"] != true && ssh_dropped(blocked["host_block"].as_str().unwrap_or_default()) {
            tokio::time::sleep(Duration::from_secs(10)).await;
            blocked = super::macos::block_host(LIMA_INSTANCE).await;
        }
        if blocked["host_blocked"] != true {
            let _ = self.stop().await;
            return Err(format!("the cluster VM's firewall could not be set, so it was stopped ({})", blocked["host_block"].as_str().unwrap_or("no reason given")));
        }
        let arch = Target::current().map(|t| t.arch).ok_or("this Mac's CPU is unknown")?;
        let said = self.in_guest(true, &["sh".into(), "-c".into(), guest_tools_script(arch)?], INIT_SECONDS).await?;
        if said.contains(GUEST_TOOLS_OK) {
            Ok(())
        } else {
            Err(format!("kind, kubectl and helm were not set up in the cluster VM: {}", said.trim().chars().take(300).collect::<String>()))
        }
    }

    /// kind, kubectl or helm inside the Mac's cluster VM ([`guest_call`]): inputs copied in,
    /// the call as root, outputs copied back to the Mac, the staging folder removed.
    async fn guest_tool(&self, exe: &Path, args: &[String], seconds: u64) -> Result<String, String> {
        let call = guest_call(exe, args, &crate::app_data_dir().join("k8s"), &super::super::paths::root(), &crate::api::uuid4());
        let done = async {
            if !call.inputs.is_empty() {
                let mut mkdir = vec!["mkdir".to_string(), "-p".to_string()];
                mkdir.extend(call.inputs.iter().map(|(_, folder)| folder.clone()));
                self.in_guest(false, &mkdir, 60).await?;
                for (from, folder) in &call.inputs {
                    let copy = vec!["copy".into(), "-r".into(), from.to_string_lossy().into_owned(), format!("{LIMA_INSTANCE}:{folder}/")];
                    self.limactl(copy, LOAD_SECONDS).await?;
                }
            }
            let out = self.in_guest(true, &["sh".into(), "-c".into(), call.script()], seconds).await?;
            for (_, staged, to) in &call.outputs {
                if let Some(parent) = to.parent() {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                self.limactl(vec!["copy".into(), format!("{LIMA_INSTANCE}:{staged}"), to.to_string_lossy().into_owned()], 120).await?;
            }
            Ok::<String, String>(out)
        }
        .await;
        if call.staged() {
            let _ = self.in_guest(true, &["rm".into(), "-rf".into(), call.stage.clone()], 60).await;
        }
        done
    }
}

impl Default for RealHost {
    fn default() -> Self {
        Self::new()
    }
}

impl Host for RealHost {
    async fn facts(&self) -> Facts {
        let target = Target::current();
        let memory_bytes = tokio::task::spawn_blocking(|| crate::proc::memory().0).await.unwrap_or(0);
        let windows = target.map(|t| t.os) == Some(Os::Windows);
        let (wsl_reason, wsl_version) = if windows { (wsl::state().await.reason().map(String::from), wsl_version().await) } else { (None, None) };
        Facts { target, memory_bytes, wsl_reason, wsl_version }
    }

    async fn prepare(&self) -> Result<(), String> {
        let driver = match Target::current().map(|t| t.os) {
            Some(Os::Windows) => {
                let podman = runtimes::setup("podman").await;
                if podman["ok"] != true {
                    return Err(unavailable(&format!("Podman could not be set up ({})", podman["error"].as_str().unwrap_or("unknown error"))));
                }
                let bin = Path::new(podman["path"].as_str().unwrap_or_default()).join("usr").join("bin");
                let data = data_dir();
                for sub in PROFILE_DIRS {
                    let _ = tokio::fs::create_dir_all(data.join(sub)).await;
                }
                let at = data.clone();
                let name = tokio::task::spawn_blocking(move || machine_name(&at)).await.map_err(|error| error.to_string())?;
                *self.name.lock().unwrap_or_else(|poison| poison.into_inner()) = name;
                Driver::Podman { exe: bin.join("podman.exe"), env: podman_env(&data, &bin) }
            }
            // macOS and Linux: the second, mount-less Lima VM.
            Some(Os::Macos | Os::Linux) => {
                // Only looks: Lima is downloaded by the VM's own set-up (`macos::setup_lima`),
                // which on Linux checked KVM and QEMU first.
                let limactl = super::macos::limactl_in(&super::super::paths::tools_root());
                if !tokio::fs::metadata(&limactl).await.is_ok_and(|meta| meta.is_file()) {
                    return Err(unavailable(super::macos::NOT_SET_UP));
                }
                *self.name.lock().unwrap_or_else(|poison| poison.into_inner()) = LIMA_INSTANCE.into();
                let home = super::macos::lima_home();
                Driver::Lima { limactl, home }
            }
            None => return Err(unavailable("this PC's OS or CPU has no cluster tools")),
        };
        *self.driver.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(driver);
        Ok(())
    }

    async fn tools(&self) -> Result<kind::Tools, String> {
        match self.driver()? {
            // Set up in the VM after each start (`guest_ready`): nothing on the Mac.
            Driver::Lima { .. } => guest_tools(Target::current().map(|t| t.arch).ok_or("this Mac's CPU is unknown")?),
            _ => kind::ensure_tools().await,
        }
    }

    fn name(&self) -> String {
        self.name.lock().unwrap_or_else(|poison| poison.into_inner()).clone()
    }

    async fn exists(&self) -> bool {
        match self.driver() {
            Ok(Driver::Podman { .. }) => self.podman(self.machine("inspect"), 60).await.is_ok(),
            Ok(Driver::Lima { home, .. }) => tokio::fs::metadata(home.join(LIMA_INSTANCE).join("lima.yaml")).await.is_ok_and(|meta| meta.is_file()),
            Err(_) => false,
        }
    }

    async fn create(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => {
                self.podman(windows_init_args(&self.name()), INIT_SECONDS).await?;
                let said = self.shell(true, &hide_drives_script()).await?;
                if !said.contains("ducky-k8s-hidden") {
                    return Err("hiding the PC's drives did not finish".into());
                }
                self.podman(self.machine("stop"), 180).await?;
                self.start().await
            }
            Driver::Lima { .. } => {
                self.lima_up().await?;
                self.guest_ready().await
            }
        }
    }

    async fn start(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => {
                match self.podman(self.machine("start"), INIT_SECONDS).await {
                    Err(error) if !error.contains("already running") => return Err(error),
                    _ => {}
                }
                // ponytail: modules are VM-wide in WSL; loading them again each start is harmless
                let _ = self.shell(true, &format!("modprobe -a {NFT_MODULES}")).await;
                Ok(())
            }
            Driver::Lima { .. } => {
                self.lima_up().await?;
                self.guest_ready().await
            }
        }
    }

    async fn stop(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => self.podman(self.machine("stop"), 180).await.map(|_| ()),
            // A guest that hangs won't stop politely.
            Driver::Lima { .. } => match self.limactl(vec!["stop".into(), LIMA_INSTANCE.into()], 180).await {
                Ok(_) => Ok(()),
                Err(_) => self.lima_stop_force().await,
            },
        }
    }

    async fn remove(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => {
                let mut args = self.machine("rm");
                args.push("-f".into());
                self.podman(args, 300).await.map(|_| ())
            }
            Driver::Lima { .. } => self.limactl(vec!["delete".into(), "-f".into(), LIMA_INSTANCE.into()], 300).await.map(|_| ()),
        }
    }

    async fn bridge_check(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } | Driver::Lima { .. } => match self.shell(true, BRIDGE_CHECK).await {
                Ok(said) if said.contains("ducky-bridge-ok") => Ok(()),
                Ok(said) => Err(said.trim().chars().take(300).collect()),
                Err(error) => Err(error),
            },
        }
    }

    async fn shell(&self, root: bool, script: &str) -> Result<String, String> {
        match self.driver()? {
            Driver::Podman { .. } => self.podman(podman_ssh_args(&self.name(), root, script), 120).await,
            Driver::Lima { .. } => self.in_guest(root, &["sh".into(), "-c".into(), script.into()], 120).await,
        }
    }

    async fn tool(&self, exe: &Path, args: &[String], seconds: u64) -> Result<String, String> {
        if matches!(self.driver()?, Driver::Lima { .. }) {
            return self.guest_tool(exe, args, seconds).await;
        }
        let env = self.tool_env()?;
        run(exe, args, &env, seconds).await
    }

    async fn save_image(&self, image: &str, dest: &Path) -> Result<(), String> {
        let args: Vec<String> = vec!["save".into(), "--format".into(), "docker-archive".into(), "-o".into(), dest.to_string_lossy().into_owned(), image.into()];
        match self.driver()? {
            Driver::Podman { exe, .. } => {
                // Built images live in Ducky's own Podman machine: its private profile and name.
                let main = crate::app_data_dir().join("vm").join("podman");
                let name = tokio::fs::read_to_string(main.join("machine-name")).await.map_err(|_| "Ducky's image machine is not set up yet".to_string())?;
                let bin = exe.parent().map(Path::to_path_buf).unwrap_or_default();
                run(&exe, &args, &container_env(&podman_env(&main, &bin), name.trim()), LOAD_SECONDS).await.map(|_| ())
            }
            Driver::Lima { .. } => {
                // Built images live in Ducky's own VM: saved there, copied to `dest` on the Mac
                // (outside every sandbox), and `kind load` copies that into the cluster VM.
                // Neither VM gets a mount for it.
                let vm = super::engine::machine_for(super::engine::Os::current(), &super::engine::Paths::this_ducky());
                let (argv, copy, gone) = lima_save_args(&vm, image, dest, &crate::api::uuid4());
                let saved = match self.limactl(argv, LOAD_SECONDS).await {
                    Ok(_) => self.limactl(copy, LOAD_SECONDS).await.map(|_| ()),
                    Err(error) => Err(error),
                };
                let _ = self.limactl(gone, 60).await;
                saved
            }
        }
    }

    async fn network_rm(&self, network: &str) -> Result<(), String> {
        let args: Vec<String> = vec!["network".into(), "rm".into(), network.into()];
        match self.driver()? {
            Driver::Podman { .. } => self.podman(args, 60).await.map(|_| ()),
            Driver::Lima { .. } => self.in_guest(true, &guest_podman(&args), 60).await.map(|_| ()),
        }
    }

    async fn node(&self, verb: &str, node: &str) -> Result<(), String> {
        let args: Vec<String> = vec![verb.into(), node.into()];
        match self.driver()? {
            Driver::Podman { .. } => self.podman(args, 120).await.map(|_| ()),
            Driver::Lima { .. } => self.in_guest(true, &guest_podman(&args), 120).await.map(|_| ()),
        }
    }

    async fn limit_node(&self, node: &str, share: Budget) -> Result<(), String> {
        let args = rootless::node_cap_args(node, share);
        match self.driver()? {
            Driver::Podman { .. } => self.podman(args, 60).await.map(|_| ()),
            Driver::Lima { .. } => self.in_guest(true, &guest_podman(&args), 60).await.map(|_| ()),
        }
    }
}

/// `podman <args>` in the Mac's cluster VM (run as root: kind's nodes are rootful there).
fn guest_podman(args: &[String]) -> Vec<String> {
    std::iter::once("podman".to_string()).chain(args.iter().cloned()).collect()
}

/// The three `limactl` calls that hand `image` from Ducky's own VM `vm` to `dest` on the Mac:
/// `podman save` into the VM's /tmp, `limactl copy` out, and the VM's copy removed.
pub fn lima_save_args(vm: &str, image: &str, dest: &Path, id: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let tmp = format!("/tmp/ducky-load-{id}.tar");
    let save: Vec<String> = ["podman", "save", "--format", "docker-archive", "-o", &tmp, image].map(String::from).into();
    (
        lima_shell_args(vm, false, &save),
        vec!["copy".into(), format!("{vm}:{tmp}"), dest.to_string_lossy().into_owned()],
        lima_shell_args(vm, false, &["rm".into(), "-f".into(), tmp]),
    )
}

/// Ducky's one cluster machine.
pub static MACHINE: LazyLock<ClusterMachine<RealHost>> = LazyLock::new(|| ClusterMachine::new(RealHost::new()));
static WATCHING: AtomicBool = AtomicBool::new(false);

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

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::sync::Arc;

    const GB: u64 = 1024 * 1024 * 1024;

    fn facts(os: Os, arch: Arch, memory_gb: u64) -> Facts {
        let windows = os == Os::Windows;
        Facts { target: Some(Target { os, arch }), memory_bytes: memory_gb * GB, wsl_reason: None, wsl_version: windows.then_some((2, 7, 5)) }
    }

    #[derive(Default)]
    struct Fake {
        small: bool,
        old_wsl: bool,
        arm: bool,
        shows_drives: bool,
        no_bridge: bool,
        made: AtomicBool,
        creates: AtomicU32,
        starts: AtomicU32,
        stops: AtomicU32,
        removes: AtomicU32,
        tool_calls: AtomicU32,
        rootless_refusal: Option<String>,
        pvcs: String,
        pvc_fails: bool,
        /// What `kubectl get pods|events -A -o json` answers.
        pods: String,
        events: String,
        calls: Mutex<Vec<Vec<String>>>,
        saved: Mutex<Vec<PathBuf>>,
        /// The clusters kind has in the machine: they outlive a `ClusterMachine` (a restart).
        kind_clusters: Mutex<Vec<String>>,
        /// `kind create` fails (after making a half cluster, as kind can).
        create_fails: bool,
        /// How many `limit_node` calls fail before one works.
        cap_fails: AtomicU32,
        /// How many `kind create` calls fail on the stale aardvark-dns bind before one works.
        dns_fails: AtomicU32,
        /// The containers that run in the machine (`podman ps -q`).
        nodes_up: Mutex<String>,
        /// How long a stop takes (ms), whether one runs, and whether a start came in the middle.
        stop_ms: u64,
        stopping: AtomicBool,
        started_mid_stop: AtomicBool,
        /// How long a `kind create` takes (ms), and how many ran at once at most.
        create_ms: u64,
        creating: AtomicU32,
        most_creating: AtomicU32,
    }

    impl Fake {
        fn touched(&self) -> u32 {
            [&self.tool_calls, &self.creates, &self.starts, &self.stops, &self.removes].iter().map(|n| n.load(Ordering::SeqCst)).sum()
        }
    }

    impl Host for Arc<Fake> {
        async fn facts(&self) -> Facts {
            let mut facts = facts(Os::Windows, if self.arm { Arch::Arm64 } else { Arch::X64 }, if self.small { 4 } else { 16 });
            if self.old_wsl {
                facts.wsl_version = Some((2, 5, 7));
            }
            facts
        }
        async fn prepare(&self) -> Result<(), String> {
            self.rootless_refusal.clone().map_or(Ok(()), Err)
        }
        async fn tool(&self, exe: &Path, args: &[String], _seconds: u64) -> Result<String, String> {
            let mut call = vec![exe.to_string_lossy().into_owned()];
            call.extend(args.iter().cloned());
            self.calls.lock().unwrap().push(call);
            let named = || args.iter().position(|a| a == "--name").map(|at| args[at + 1].clone()).unwrap_or_default();
            if args.starts_with(&["create".into(), "cluster".into()]) || args.starts_with(&["export".into(), "kubeconfig".into()]) {
                let at = args.iter().position(|a| a == "--kubeconfig").unwrap() + 1;
                std::fs::write(&args[at], "apiVersion: v1\n").unwrap();
            }
            if args.starts_with(&["create".into(), "cluster".into()]) && self.create_ms > 0 {
                let now = self.creating.fetch_add(1, Ordering::SeqCst) + 1;
                self.most_creating.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(self.create_ms)).await;
                self.creating.fetch_sub(1, Ordering::SeqCst);
            }
            if args.starts_with(&["create".into(), "cluster".into()]) {
                self.kind_clusters.lock().unwrap().push(named());
                if self.dns_fails.load(Ordering::SeqCst) > 0 {
                    self.dns_fails.fetch_sub(1, Ordering::SeqCst);
                    return Err("ERROR: failed to create cluster: command \"podman run --network kind ...\" failed: netavark: aardvark-dns failed to start: Error from child process\nError starting server failed to bind udp listener on [fc00:f853:ccd:e793::1]:53: IO error: Address already in use (os error 98)".into());
                }
                if self.create_fails {
                    return Err("ERROR: failed to create cluster: node never became ready".into());
                }
            }
            if args.starts_with(&["delete".into(), "cluster".into()]) {
                let name = named();
                self.kind_clusters.lock().unwrap().retain(|c| *c != name);
            }
            if args.starts_with(&["get".into(), "clusters".into()]) {
                return Ok(self.kind_clusters.lock().unwrap().join("\n"));
            }
            if args.starts_with(&["get".into(), "pvc".into()]) {
                return if self.pvc_fails { Err("connection refused".into()) } else { Ok(self.pvcs.clone()) };
            }
            if args.starts_with(&["get".into(), "pods".into()]) {
                return Ok(self.pods.clone());
            }
            if args.starts_with(&["get".into(), "events".into()]) {
                return Ok(self.events.clone());
            }
            Ok(String::new())
        }
        async fn save_image(&self, image: &str, dest: &Path) -> Result<(), String> {
            std::fs::write(dest, image).unwrap();
            self.saved.lock().unwrap().push(dest.to_path_buf());
            Ok(())
        }
        async fn limit_node(&self, node: &str, share: Budget) -> Result<(), String> {
            self.calls.lock().unwrap().push(rootless::node_cap_args(node, share));
            if self.cap_fails.load(Ordering::SeqCst) > 0 {
                self.cap_fails.fetch_sub(1, Ordering::SeqCst);
                return Err("Error: cgroup v2 memory controller not delegated".into());
            }
            Ok(())
        }
        async fn node(&self, verb: &str, node: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(vec!["node".into(), verb.into(), node.into()]);
            Ok(())
        }
        async fn network_rm(&self, network: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(vec!["network".into(), "rm".into(), network.into()]);
            Ok(())
        }
        async fn tools(&self) -> Result<kind::Tools, String> {
            self.tool_calls.fetch_add(1, Ordering::SeqCst);
            Ok(kind::Tools { kind: "kind.exe".into(), kubectl: "kubectl.exe".into(), helm: "helm.exe".into() })
        }
        fn name(&self) -> String {
            "uefn-ducky-1a2b3c4d-k8s".into()
        }
        async fn exists(&self) -> bool {
            self.made.load(Ordering::SeqCst)
        }
        async fn create(&self) -> Result<(), String> {
            self.creates.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.made.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn start(&self) -> Result<(), String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.started_mid_stop.fetch_or(self.stopping.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        }
        async fn stop(&self) -> Result<(), String> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            self.stopping.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(self.stop_ms)).await;
            self.stopping.store(false, Ordering::SeqCst);
            Ok(())
        }
        async fn remove(&self) -> Result<(), String> {
            self.removes.fetch_add(1, Ordering::SeqCst);
            self.made.store(false, Ordering::SeqCst);
            Ok(())
        }
        async fn bridge_check(&self) -> Result<(), String> {
            if self.no_bridge {
                Err("netavark: nftables: Could not process rule: No such file or directory".into())
            } else {
                Ok(())
            }
        }
        async fn shell(&self, root: bool, script: &str) -> Result<String, String> {
            if script == NODES_UP {
                assert!(root, "kind's nodes are root's containers");
                return Ok(self.nodes_up.lock().unwrap().clone());
            }
            assert_eq!(script, drive_check_script());
            Ok(if self.shows_drives { format!("{WSL_C}\n{LISTED}\n") } else { format!("{WSL_OWN}\n{LISTED}\n") })
        }
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn owner(sandbox: &str) -> OwnerKey {
        OwnerKey::new("b852d893-a587-4e26", sandbox)
    }

    fn kinds(fake: &Fake, verb: &str) -> Vec<Vec<String>> {
        fake.calls.lock().unwrap().iter().filter(|c| c[0] == "kind.exe" && c.get(1).map(String::as_str) == Some(verb)).cloned().collect()
    }

    #[test]
    fn each_sandbox_gets_its_own_cluster_name() {
        let (a, b) = (cluster_name(&owner("box-1")), cluster_name(&owner("box-2")));
        assert_ne!(a, b);
        assert_eq!(a, cluster_name(&owner("box-1")), "stable across restarts");
        assert!(a.starts_with("ducky-b852d893-a58-") && a.len() + "-control-plane".len() <= 63, "{a}");
        assert!(a.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
        assert!(cluster_name(&OwnerKey::new("", "x")).starts_with("ducky-chat-"));
        assert!(kind_config().contains("apiServerAddress: \"127.0.0.1\"") && !kind_config().contains("extraMounts"));
    }

    #[tokio::test]
    async fn the_kubeconfig_stays_in_duckys_data_folder() {
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        let answer = machine.start_cluster(&owner("box-1")).await;
        assert_eq!(answer["ok"], true, "{answer}");
        let kubeconfig = machine.kubeconfig(&cluster_name(&owner("box-1")));
        assert!(kubeconfig.is_file());
        assert!(!answer.to_string().contains(".kubeconfig"), "the answer never hands out the kubeconfig: {answer}");
        assert_eq!((answer["memory_mb"].as_u64(), answer["api"].as_str()), (Some(2048), Some("127.0.0.1")));
        let create = &kinds(&fake, "create")[0];
        assert!(create.contains(&kind::NODE_IMAGE.to_string()) && create.contains(&kubeconfig.to_string_lossy().into_owned()));
        assert!(fake.calls.lock().unwrap().iter().any(|c| c[0] == "update" && c.contains(&"2048m".to_string())), "the node is held to its share");
        let default = ClusterMachine::new(Arc::new(Fake::default())).kubeconfig("ducky-x");
        assert!(default.starts_with(crate::app_data_dir().join("k8s")));
        assert!(!super::super::super::paths::is_inside(&default, &super::super::super::paths::root()), "never in a sandbox");
    }

    #[tokio::test]
    async fn two_backends_bring_their_clusters_up_one_at_a_time() {
        // Mac vm-x64-cluster: each live case's backend started a kind cluster in the one cluster
        // VM at the same moment, and every kubeadm init timed out.
        let fake = Arc::new(Fake { create_ms: 150, ..Fake::default() });
        let lock = scratch().join("cluster-start.lock");
        let backend = || ClusterMachine { start_lock: lock.clone(), ..ClusterMachine::with_dir(fake.clone(), scratch()) };
        let (a, b) = (backend(), backend());
        let (first, second) = (owner("box-1"), owner("box-2"));
        let (one, two) = tokio::join!(a.start_cluster(&first), b.start_cluster(&second));
        assert_eq!((one["ok"].clone(), two["ok"].clone()), (json!(true), json!(true)), "{one} {two}");
        assert_eq!(fake.most_creating.load(Ordering::SeqCst), 1, "one kind create at a time");
        assert_eq!(kinds(&fake, "create").len(), 2);
        // A third backend waits its turn, then sees both and is refused by the limit.
        let third = backend().start_cluster(&owner("box-3")).await;
        assert!(third["error"].as_str().unwrap_or_default().contains("Stop one with sandbox_k8s_stop"), "{third}");
        assert_eq!(kinds(&fake, "create").len(), 2, "no third create");
        // The production lock is one per machine name, outside any one data folder.
        assert!(start_lock("ducky-k8s").starts_with(std::env::temp_dir()) && start_lock("ducky-k8s").ends_with("ducky-k8s.lock"));
    }

    #[tokio::test]
    async fn at_most_two_clusters_run() {
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        for sandbox in ["box-1", "box-2"] {
            assert_eq!(machine.start_cluster(&owner(sandbox)).await["ok"], true);
        }
        let again = machine.start_cluster(&owner("box-1")).await;
        assert_eq!((again["ok"].clone(), again["already"].clone()), (json!(true), json!(true)), "one cluster per sandbox");
        let third = machine.start_cluster(&owner("box-3")).await;
        assert_eq!(third["ok"], false);
        assert!(third["error"].as_str().unwrap().contains("Stop one with sandbox_k8s_stop"));
        assert_eq!(kinds(&fake, "create").len(), 2);
    }

    fn nodes(fake: &Fake, verb: &str) -> usize {
        fake.calls.lock().unwrap().iter().filter(|c| c[0] == "node" && c[1] == verb).count()
    }

    #[tokio::test]
    async fn after_a_restart_a_start_adopts_the_cluster_and_deletes_nothing() {
        let (fake, dir) = (Arc::new(Fake::default()), scratch());
        let before = ClusterMachine::with_dir(fake.clone(), dir.clone());
        assert_eq!(before.start_cluster(&owner("box-1")).await["ok"], true);
        // Ducky restarts: a new registry, the same machine and data folder.
        let after = ClusterMachine::with_dir(fake.clone(), dir.clone());
        let answer = after.start_cluster(&owner("box-1")).await;
        let cluster = cluster_name(&owner("box-1"));
        assert_eq!((&answer["ok"], &answer["adopted"], &answer["cluster"]), (&json!(true), &json!(true), &json!(cluster)), "{answer}");
        assert_eq!((kinds(&fake, "create").len(), kinds(&fake, "delete").len()), (1, 0), "never made again, never deleted");
        assert_eq!(nodes(&fake, "start"), 1, "its stopped node is started");
        assert!(fake.calls.lock().unwrap().iter().any(|c| c[0] == "kubectl.exe" && c[1..3] == ["wait", "--for=condition=Ready"]), "and waited for");
        assert!(after.kubeconfig(&cluster).is_file());
        // A kubeconfig lost in between is exported again, not a reason to make a new cluster.
        std::fs::remove_file(after.kubeconfig(&cluster)).unwrap();
        let again = ClusterMachine::with_dir(fake.clone(), dir);
        assert_eq!(again.start_cluster(&owner("box-1")).await["adopted"], true);
        assert_eq!((kinds(&fake, "create").len(), kinds(&fake, "export").len()), (1, 1));
    }

    #[tokio::test]
    async fn after_a_restart_a_command_wakes_the_node_once_and_a_gone_cluster_is_none() {
        let (fake, dir, sandbox) = (Arc::new(Fake::default()), scratch(), scratch());
        ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
        let after = ClusterMachine::with_dir(fake.clone(), dir.clone());
        for _ in 0..2 {
            assert_eq!(after.command(&owner("box-1"), "kubectl get pvc", &sandbox).await["ok"], true);
        }
        assert_eq!(nodes(&fake, "start"), 1, "woken on first use only");
        assert_eq!(after.clusters().len(), 1, "registered again");
        // A kubeconfig whose cluster is gone (deleted by hand): no cluster, the leftover removed.
        fake.kind_clusters.lock().unwrap().clear();
        let fresh = ClusterMachine::with_dir(fake.clone(), dir.clone());
        assert_eq!(fresh.command(&owner("box-1"), "kubectl get pods", &sandbox).await["error"], NO_CLUSTER);
        assert!(!fresh.kubeconfig(&cluster_name(&owner("box-1"))).exists());
    }

    #[tokio::test]
    async fn after_a_restart_the_cluster_is_listed_for_its_chat_without_touching_the_machine() {
        let (fake, dir) = (Arc::new(Fake::default()), scratch());
        ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
        let (calls, touched) = (fake.calls.lock().unwrap().len(), fake.touched());
        // Ducky restarts: nothing in memory, the cluster still in the machine.
        let after = ClusterMachine::with_dir(fake.clone(), dir.clone());
        assert_eq!(after.clusters(), [(cluster_name(&owner("box-1")), owner("box-1"), false)], "listed for its chat, not running until used");
        assert_eq!((fake.calls.lock().unwrap().len(), fake.touched()), (calls, touched), "listing starts, runs and creates nothing");
        // A record whose name isn't its owner's cluster name was not made for that owner.
        std::fs::write(dir.join("ducky-x-00000000.owner.json"), r#"{"chat":"b852d893-a587-4e26","sandbox":"box-1"}"#).unwrap();
        assert_eq!(after.clusters().len(), 1);
        // Used again: adopted and listed once, running; stopped: no longer listed.
        assert_eq!(after.start_cluster(&owner("box-1")).await["adopted"], true);
        assert_eq!(after.clusters(), [(cluster_name(&owner("box-1")), owner("box-1"), true)]);
        assert_eq!(after.stop_cluster(&owner("box-1"), Ok(0)).await["ok"], true);
        assert!(after.clusters().is_empty(), "{:?}", after.clusters());
    }

    fn network_removals(fake: &Fake) -> usize {
        fake.calls.lock().unwrap().iter().filter(|c| c[..2] == ["network", "rm"]).count()
    }

    #[tokio::test]
    async fn a_start_right_after_a_stop_clears_the_stale_dns_and_retries_once() {
        // Alone: this call's half cluster is deleted, the kind network goes, the retry works.
        let fake = Arc::new(Fake { dns_fails: AtomicU32::new(1), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        let answer = machine.start_cluster(&owner("box-1")).await;
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!((kinds(&fake, "create").len(), kinds(&fake, "delete").len(), network_removals(&fake)), (2, 1, 1));
        assert_eq!(*fake.kind_clusters.lock().unwrap(), [cluster_name(&owner("box-1"))]);
        // Only once: a second bind failure is the answer, not a loop.
        let fake = Arc::new(Fake { dns_fails: AtomicU32::new(2), ..Fake::default() });
        let answer = ClusterMachine::with_dir(fake.clone(), scratch()).start_cluster(&owner("box-1")).await;
        assert_eq!(answer["ok"], false);
        assert!(answer["error"].as_str().unwrap().contains("Address already in use"), "{answer}");
        assert_eq!(kinds(&fake, "create").len(), 2);
        // Another cluster running: the shared network is never removed, and that cluster stays.
        let (fake, dir) = (Arc::new(Fake::default()), scratch());
        let machine = ClusterMachine::with_dir(fake.clone(), dir);
        assert_eq!(machine.start_cluster(&owner("box-1")).await["ok"], true);
        fake.dns_fails.store(1, Ordering::SeqCst);
        assert_eq!(machine.start_cluster(&owner("box-2")).await["ok"], true);
        assert_eq!(network_removals(&fake), 0, "box-1 still uses it");
        let deleted: Vec<String> = kinds(&fake, "delete").iter().map(|c| c[4].clone()).collect();
        assert_eq!(deleted, [cluster_name(&owner("box-2"))], "only the new name's half cluster");
        assert!(fake.kind_clusters.lock().unwrap().contains(&cluster_name(&owner("box-1"))));
    }

    #[tokio::test]
    async fn the_last_clusters_stop_takes_its_network_and_another_stop_leaves_it() {
        let (fake, dir) = (Arc::new(Fake::default()), scratch());
        let machine = ClusterMachine::with_dir(fake.clone(), dir);
        for sandbox in ["box-1", "box-2"] {
            assert_eq!(machine.start_cluster(&owner(sandbox)).await["ok"], true);
        }
        assert_eq!(machine.stop_cluster(&owner("box-1"), Ok(0)).await["ok"], true);
        assert_eq!(network_removals(&fake), 0, "box-2 still runs on it");
        assert_eq!(machine.stop_cluster(&owner("box-2"), Ok(0)).await["ok"], true);
        assert_eq!(network_removals(&fake), 1, "the last one gone: the network and its DNS go");
        assert!(stale_dns("aardvark-dns failed to start: failed to bind udp listener on [fc00::1]:53: IO error: Address already in use"));
        assert!(!stale_dns("Address already in use: 127.0.0.1:6443"));
    }

    #[tokio::test]
    async fn clusters_from_before_a_restart_count_against_the_limit() {
        let (fake, dir) = (Arc::new(Fake::default()), scratch());
        let before = ClusterMachine::with_dir(fake.clone(), dir.clone());
        for sandbox in ["box-1", "box-2"] {
            assert_eq!(before.start_cluster(&owner(sandbox)).await["ok"], true);
        }
        let after = ClusterMachine::with_dir(fake.clone(), dir);
        let third = after.start_cluster(&owner("box-3")).await;
        assert_eq!(third["refused"], true, "{third}");
        assert!(third["error"].as_str().unwrap().contains(&cluster_name(&owner("box-1"))));
        assert_eq!(after.start_cluster(&owner("box-2")).await["adopted"], true, "an existing one is adopted, not counted twice");
        assert_eq!(kinds(&fake, "create").len(), 2);
    }

    #[tokio::test]
    async fn a_failed_create_deletes_only_what_it_made() {
        let (fake, dir) = (Arc::new(Fake::default()), scratch());
        ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
        let failing = Arc::new(Fake { create_fails: true, ..Fake::default() });
        *failing.kind_clusters.lock().unwrap() = fake.kind_clusters.lock().unwrap().clone();
        let machine = ClusterMachine::with_dir(failing.clone(), dir.clone());
        let answer = machine.start_cluster(&owner("box-2")).await;
        assert_eq!(answer["ok"], false, "{answer}");
        let deleted: Vec<String> = kinds(&failing, "delete").iter().map(|c| c[4].clone()).collect();
        assert_eq!(deleted, [cluster_name(&owner("box-2"))], "only the new name");
        assert_eq!(*failing.kind_clusters.lock().unwrap(), [cluster_name(&owner("box-1"))], "box-1's cluster stays");
        assert!(machine.kubeconfig(&cluster_name(&owner("box-1"))).is_file());
        // box-1 itself, after a restart with a failing kind: adopted, `kind create` never runs.
        assert_eq!(machine.start_cluster(&owner("box-1")).await["adopted"], true);
        assert_eq!(kinds(&failing, "create").len(), 1);
    }

    #[tokio::test]
    async fn a_node_that_cant_be_capped_never_runs() {
        // One failure: the retry holds it.
        let fake = Arc::new(Fake { cap_fails: AtomicU32::new(1), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        let answer = machine.start_cluster(&owner("box-1")).await;
        assert_eq!((&answer["ok"], &answer["memory_capped"]), (&json!(true), &json!(true)), "{answer}");
        // Two: a new cluster is removed, never left running uncapped.
        let fake = Arc::new(Fake { cap_fails: AtomicU32::new(2), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        let answer = machine.start_cluster(&owner("box-1")).await;
        assert_eq!(answer["ok"], false);
        assert!(answer["error"].as_str().unwrap().contains("memory share"), "{answer}");
        assert_eq!(kinds(&fake, "delete").len(), 1);
        assert!(machine.clusters().is_empty());
        // An adopted one is stopped again, its data kept (no delete).
        let (fake, dir) = (Arc::new(Fake::default()), scratch());
        ClusterMachine::with_dir(fake.clone(), dir.clone()).start_cluster(&owner("box-1")).await;
        fake.cap_fails.store(2, Ordering::SeqCst);
        let answer = ClusterMachine::with_dir(fake.clone(), dir).start_cluster(&owner("box-1")).await;
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(answer["error"].as_str().unwrap().contains("Its data is kept"));
        assert_eq!((nodes(&fake, "stop"), kinds(&fake, "delete").len()), (1, 0));
    }

    #[tokio::test]
    async fn a_linux_start_asks_the_rootless_check_first() {
        let refusal = "A real cluster needs systemd 252 or newer here, or Ducky's package. Use sandbox_kube_apply.";
        let fake = Arc::new(Fake { rootless_refusal: Some(refusal.into()), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        let answer = machine.start_cluster(&owner("box-1")).await;
        assert_eq!(answer["error"], refusal);
        assert_eq!(fake.touched(), 0, "nothing downloaded, made or started");
        assert!(fake.calls.lock().unwrap().is_empty());
        assert!(machine.registry().is_empty(), "the slot is given back");
    }

    /// A Deployment's crash-looping pod, a lone pod not pulled yet, and a system pod.
    const PODS: &str = r#"{"items": [
        {"metadata": {"name": "web-7c9d5-x2k", "namespace": "default", "ownerReferences": [{"kind": "ReplicaSet", "name": "web-7c9d5"}]},
         "status": {"phase": "Running", "containerStatuses": [
            {"name": "nginx", "restartCount": 3, "state": {"waiting": {"reason": "CrashLoopBackOff"}}},
            {"name": "sidecar", "restartCount": 0, "state": {"running": {"startedAt": "2026-12-18T10:00:00Z"}}}]}},
        {"metadata": {"name": "job", "namespace": "default"}, "spec": {"containers": [{"name": "busybox"}]}, "status": {"phase": "Pending"}},
        {"metadata": {"name": "coredns-1", "namespace": "kube-system"}, "status": {"phase": "Running"}}
    ]}"#;
    const EVENTS: &str = r#"{"items": [
        {"involvedObject": {"kind": "Pod", "name": "web-7c9d5-x2k", "namespace": "default"}, "type": "Normal", "reason": "Pulled", "message": "pulled", "count": 1},
        {"involvedObject": {"kind": "Pod", "name": "web-7c9d5-x2k", "namespace": "default"}, "type": "Warning", "reason": "BackOff", "message": "back-off restarting", "count": 4},
        {"involvedObject": {"kind": "Pod", "name": "other", "namespace": "default"}, "type": "Normal", "reason": "Scheduled", "message": "x", "count": 1}
    ]}"#;

    const PVCS: &str = r#"{"items": [
        {"metadata": {"name": "walls-data", "namespace": "default"}, "spec": {"resources": {"requests": {"storage": "1Gi"}}}},
        {"metadata": {"name": "orders", "namespace": "shop"}, "spec": {}},
        {"metadata": {"name": "cache", "namespace": "local-path-storage"}, "spec": {}}
    ]}"#;

    #[test]
    fn the_overview_groups_pods_under_their_workload_with_containers_and_events() {
        let out = overview_from(PODS, EVENTS, PVCS);
        // Kept claims, the cluster's own left out, the size when the claim asks for one.
        assert_eq!(out["claims"], json!([{"namespace": "default", "name": "walls-data", "size": "1Gi"}, {"namespace": "shop", "name": "orders"}]));
        assert_eq!(overview_from(PODS, EVENTS, "")["claims"], json!([]));
        assert!(claims_from("persistentvolumeclaim/x", true).is_err(), "unreadable is not none");
        assert_eq!(claims_from(PVCS, true).unwrap().len(), 3, "a stop counts the cluster's own claims too");
        let seven: Vec<Value> = (0..7).map(|i| json!({"namespace": "d", "name": format!("c{i}")})).collect();
        assert_eq!(claim_names(&seven), "d/c0, d/c1, d/c2, d/c3, d/c4, and 2 more");
        assert_eq!((&out["ok"], &out["state"]), (&json!(true), &json!("running")));
        let workloads = out["workloads"].as_array().unwrap();
        assert_eq!(workloads.len(), 2, "the system pod is left out: {out}");
        let web = workloads.iter().find(|w| w["name"] == "web").expect("the Deployment, named without the ReplicaSet hash");
        assert_eq!((&web["kind"], &web["namespace"]), (&json!("Deployment"), &json!("default")));
        let pod = &web["pods"][0];
        assert_eq!((&pod["name"], &pod["state"], &pod["restarts"]), (&json!("web-7c9d5-x2k"), &json!("CrashLoopBackOff"), &json!(3)));
        assert_eq!(pod["containers"], json!([
            {"name": "nginx", "state": "waiting", "reason": "CrashLoopBackOff", "restarts": 3},
            {"name": "sidecar", "state": "running", "reason": null, "restarts": 0}
        ]));
        assert_eq!(pod["events"].as_array().unwrap().iter().map(|e| e["reason"].as_str().unwrap()).collect::<Vec<_>>(), ["BackOff", "Pulled"], "its own events, newest first");
        let job = workloads.iter().find(|w| w["name"] == "job").unwrap();
        assert_eq!(job["kind"], "Pod");
        assert_eq!(job["pods"][0]["state"], "Pending");
        assert_eq!(job["pods"][0]["containers"], json!([{"name": "busybox", "state": "waiting", "reason": null, "restarts": 0}]));
        // Unreadable output: an empty running overview, never a panic.
        assert_eq!(overview_from("not json", "", "not json")["workloads"], json!([]));
    }

    #[tokio::test]
    async fn the_overview_reads_only_and_says_none_or_stopped_without_a_running_cluster() {
        let fake = Arc::new(Fake { pods: PODS.into(), events: EVENTS.into(), ..Fake::default() });
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        let chat = owner("box-1").chat;
        // No cluster: an empty overview, nothing asked of the machine.
        assert_eq!(machine.overview(&chat).await, json!({"ok": true, "state": "none", "cluster": null, "workloads": [], "claims": []}));
        assert_eq!(fake.touched(), 0);
        machine.start_cluster(&owner("box-1")).await;
        let cluster = cluster_name(&owner("box-1"));
        let up = machine.overview(&chat).await;
        assert_eq!((&up["state"], &up["cluster"]), (&json!("running"), &json!(cluster)));
        assert_eq!(up["workloads"].as_array().unwrap().len(), 2, "{up}");
        let kubeconfig = machine.kubeconfig(&cluster).to_string_lossy().into_owned();
        assert!(fake.calls.lock().unwrap().iter().any(|c| c[1..] == ["get", "pods", "-A", "-o", "json", "--kubeconfig", kubeconfig.as_str()]), "its own cluster's kubeconfig");
        // Another chat sees none of it.
        assert_eq!(machine.overview("another-chat").await["state"], "none");
        // A stopped machine: the cluster is named, no workloads, nothing started.
        machine.stop().await.unwrap();
        let starts = fake.starts.load(Ordering::SeqCst);
        let calls = fake.calls.lock().unwrap().len();
        assert_eq!(machine.overview(&chat).await, json!({"ok": true, "state": "stopped", "cluster": cluster, "workloads": [], "claims": []}));
        assert_eq!((fake.starts.load(Ordering::SeqCst), fake.calls.lock().unwrap().len()), (starts, calls), "a read never wakes the machine");
    }

    #[tokio::test]
    async fn commands_run_scoped_to_their_own_cluster() {
        let (fake, sandbox) = (Arc::new(Fake::default()), scratch());
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        assert_eq!(machine.command(&owner("box-1"), "kubectl get pods", &sandbox).await["error"], NO_CLUSTER);
        machine.start_cluster(&owner("box-1")).await;
        let answer = machine.command(&owner("box-1"), "kubectl get pods -n web", &sandbox).await;
        assert_eq!(answer["ok"], true, "{answer}");
        let kubeconfig = machine.kubeconfig(&cluster_name(&owner("box-1"))).to_string_lossy().into_owned();
        let last = fake.calls.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last, ["kubectl.exe", "--kubeconfig", kubeconfig.as_str(), "get", "pods", "-n", "web"]);
        let before = fake.calls.lock().unwrap().len();
        for bad in ["kubectl get pods --context other", "kubectl port-forward svc/web 80", "kubectl delete pvc data", "kubectl apply -f ../../x.yaml"] {
            assert_eq!(machine.command(&owner("box-1"), bad, &sandbox).await["refused"], true, "{bad}");
        }
        assert_eq!(fake.calls.lock().unwrap().len(), before, "a refused command never runs");
        assert_eq!(machine.command(&owner("box-2"), "kubectl get pods", &sandbox).await["error"], NO_CLUSTER, "another sandbox can't use it");
    }

    #[tokio::test]
    async fn an_image_loads_through_a_temp_archive_that_is_deleted() {
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        let answer = machine.load_image(&owner("box-1"), "web:1").await;
        assert_eq!((answer["ok"].clone(), answer["image"].clone()), (json!(true), json!("ducky-b852d893/web:1")), "{answer}");
        let archive = fake.saved.lock().unwrap()[0].clone();
        assert!(!archive.exists(), "the archive is deleted");
        assert!(!super::super::super::paths::is_inside(&archive, &super::super::super::paths::root()));
        assert_eq!(kinds(&fake, "load")[0][2..4], ["image-archive".to_string(), archive.to_string_lossy().into_owned()]);
        for bad in ["../x", "Web", "a/b", "x:", ""] {
            assert_eq!(machine.load_image(&owner("box-1"), bad).await["refused"], true, "{bad}");
        }
    }

    #[tokio::test]
    async fn retained_data_keeps_the_cluster() {
        let cases: [(Result<usize, String>, &str, bool, &str); 5] = [
            (Ok(1), "", false, "keeps 1 named volume"),
            (Err("index unreadable".into()), "", false, "can't tell"),
            (Ok(0), r#"{"items": [{"metadata": {"name": "data-db-0", "namespace": "default"}}]}"#, false, "holds 1 PersistentVolumeClaim(s) with data (default/data-db-0)"),
            (Ok(0), "persistentvolumeclaim/data-db-0", false, "couldn't list"),
            (Ok(0), "", true, "couldn't list"),
        ];
        for (retained, pvcs, pvc_fails, said) in cases {
            let fake = Arc::new(Fake { pvcs: pvcs.into(), pvc_fails, ..Fake::default() });
            let machine = ClusterMachine::with_dir(fake.clone(), scratch());
            machine.start_cluster(&owner("box-1")).await;
            let answer = machine.stop_cluster(&owner("box-1"), retained).await;
            assert_eq!(answer["refused"], true, "{said}");
            assert!(answer["error"].as_str().unwrap().contains(said), "{answer}");
            assert_eq!(answer["explain"], STOP_EXPLAINED);
            assert!(kinds(&fake, "delete").is_empty() && machine.kubeconfig(&cluster_name(&owner("box-1"))).is_file());
        }
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        let unknown = machine.stop_cluster(&owner("box-9"), Ok(0)).await;
        assert!(unknown["error"].as_str().unwrap().contains("Nothing was deleted"));
        assert!(fake.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_owned_empty_cluster_is_deleted_with_its_kubeconfig() {
        let fake = Arc::new(Fake::default());
        let dir = scratch();
        let machine = ClusterMachine::with_dir(fake.clone(), dir.clone());
        machine.start_cluster(&owner("box-1")).await;
        machine.cluster_started(); // a second cluster's count, to see only one is given back
        let answer = machine.stop_cluster(&owner("box-1"), Ok(0)).await;
        assert_eq!((answer["ok"].clone(), answer["explain"].clone()), (json!(true), json!(STOP_EXPLAINED)), "{answer}");
        let cluster = cluster_name(&owner("box-1"));
        assert_eq!(kinds(&fake, "delete")[0][3..5], ["--name".to_string(), cluster.clone()]);
        assert!(!machine.kubeconfig(&cluster).exists() && !dir.join(format!("{cluster}.kind.yaml")).exists());
        assert!(machine.registry().is_empty());
        assert!(!machine.idle_expired(Instant::now() + IDLE_STOP), "one cluster is still counted");
        machine.cluster_stopped();
        assert!(machine.idle_expired(Instant::now() + IDLE_STOP));
    }

    #[tokio::test]
    async fn listing_clusters_starts_nothing() {
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.mark(true);
        machine.registry().insert("ducky-c1-shop".into(), owner("box-1"));
        machine.registry().insert("ducky-c2-blog".into(), OwnerKey::new("c2", "box-2"));
        let listed = machine.clusters();
        assert_eq!(listed, [("ducky-c1-shop".to_string(), owner("box-1"), true), ("ducky-c2-blog".to_string(), OwnerKey::new("c2", "box-2"), true)]);
        assert_eq!(fake.touched(), 0);
        assert!(fake.calls.lock().unwrap().is_empty(), "no kind, kubectl or podman call");
        let _: fn() -> Vec<(String, OwnerKey, bool)> = list; // the inventory's ClusterList shape
    }

    #[tokio::test]
    async fn a_stopped_machine_lists_its_clusters_as_not_running() {
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::with_dir(fake.clone(), scratch());
        machine.start_cluster(&owner("box-1")).await;
        assert!(machine.clusters()[0].2);
        machine.stop().await.unwrap();
        let listed = machine.clusters();
        assert_eq!(listed, [(cluster_name(&owner("box-1")), owner("box-1"), false)]);
        let calls = fake.calls.lock().unwrap().len();
        let _ = machine.clusters();
        assert_eq!(fake.calls.lock().unwrap().len(), calls);
    }

    /// This file's code, without its tests (so a test's own strings never match).
    fn code() -> &'static str {
        include_str!("cluster.rs").split("#[cfg(test)]").next().unwrap()
    }

    #[test]
    fn the_cluster_machine_gets_a_private_appdata() {
        let data = data_dir();
        let env = podman_env(&data, Path::new(r"C:\tools\podman\usr\bin"));
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        assert_eq!(get("APPDATA"), Some(data.join("appdata").to_string_lossy().into_owned()));
        assert_ne!(std::env::var("APPDATA").ok(), get("APPDATA"), "never the person's own profile");
        for (key, sub) in [("USERPROFILE", "home"), ("HOME", "home"), ("XDG_DATA_HOME", "data"), ("TEMP", "temp"), ("TMP", "temp"), ("APPDATA", "appdata")] {
            assert_eq!(get(key), Some(data.join(sub).to_string_lossy().into_owned()), "{key}");
            assert!(PROFILE_DIRS.contains(&sub), "{sub} is created before Podman runs");
        }
    }

    #[test]
    fn cluster_container_commands_name_the_cluster_machine() {
        let base = vec![("HOME".to_string(), "h".to_string()), (CONNECTION.to_string(), "podman-machine-default".to_string())];
        let env = container_env(&base, "uefn-ducky-1a2b3c4d-k8s");
        let named: Vec<_> = env.iter().filter(|(k, _)| k == CONNECTION).map(|(_, v)| v.as_str()).collect();
        assert_eq!(named, ["uefn-ducky-1a2b3c4d-k8s"], "the person's default connection is replaced");
        assert!(env.contains(&("HOME".to_string(), "h".to_string())));
        // RealHost::podman names the machine on every call that is not `podman machine …`.
        let source = code();
        assert!(source.contains("run(&exe, &args, &container_env(&env, &self.connection()), seconds)"));
        assert!(source.contains("format!(\"{}-root\", self.name())"), "the rootful machine's connection");
        assert!(source.contains("args.first().map(String::as_str) == Some(\"machine\")"));
    }

    #[test]
    fn cluster_podman_calls_never_read_stdin() {
        // S1.13: `machine start` of a non-default machine can wait on a hidden [y/N] prompt.
        let source = code();
        let run_fn = source.split("async fn run(").nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap();
        assert!(run_fn.contains(".stdin(Stdio::null())"), "{run_fn}");
        let piped = [".stdin(Stdio::", "piped())"].concat();
        let inherited = [".stdin(Stdio::", "inherit())"].concat();
        assert!(!source.contains(&piped) && !source.contains(&inherited));
        assert_eq!(source.matches("tokio::process::Command::new(").count(), 2, "run and wsl_version only");
    }

    #[test]
    fn the_cluster_machine_is_made_with_drive_mounting_off() {
        let args = windows_init_args("uefn-ducky-1a2b3c4d-k8s");
        assert_eq!(args, ["machine", "init", "uefn-ducky-1a2b3c4d-k8s", "--now", "--rootful", "--cpus", "2", "--memory", "4096", "--disk-size", "40"]);
        assert!(!args.iter().any(|arg| arg.starts_with("-v") || arg == "--volume"));
        let script = hide_drives_script();
        assert!(script.contains("[automount]\\nenabled=false\\nmountFsTab=false"), "{script}");
        assert!(script.contains("[interop]\\nenabled=false\\nappendWindowsPath=false"), "{script}");
        assert!(script.contains("grep -v ' drvfs ' /etc/fstab") && script.ends_with("echo ducky-k8s-hidden"));
        let lima = lima_create_args(LIMA_INSTANCE);
        assert!(lima.contains(&"--mount-none".to_string()) && lima.contains(&"--memory=4".to_string()));
        // GitHub's Intel Macs (DUCKY_TEST_VM_CPUS=1) boot a vz guest with one CPU only; anything
        // else, or no override, keeps the cluster VM's two.
        assert!(lima_create_args_with(LIMA_INSTANCE, Some("1")).contains(&"--cpus=1".to_string()));
        for other in [None, Some(""), Some("0"), Some("3"), Some("two")] {
            assert!(lima_create_args_with(LIMA_INSTANCE, other).contains(&"--cpus=2".to_string()), "{other:?}");
        }
        // Only a dropped ssh is tried once more, never rules the guest refused.
        assert!(ssh_dropped("the guest firewall refused the rules: kex_exchange_identification: read: Connection reset by peer"));
        assert!(!ssh_dropped("the guest firewall refused the rules: iptables: Bad rule (does a matching rule exist in that chain?)"));
        assert!(!lima.iter().any(|arg| arg.starts_with("--mount=") || arg.starts_with("--set")));
        // This computer's VM type: QEMU (with KVM) for Linux's cluster VM, vz for the Mac's.
        assert!(lima.contains(&format!("--vm-type={}", super::super::macos::vm_type())));
        assert_ne!(LIMA_INSTANCE, "ducky", "never Ducky's own VM, which mounts the sandboxes folder");
        let data = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        let name = machine_name(&data);
        assert!(name.starts_with("uefn-ducky-") && name.ends_with("-k8s"), "{name}");
        assert_eq!(machine_name(&data), name, "kept once made");
        let _ = std::fs::remove_dir_all(data);
    }

    /// WSL 3.0.5's mounts in a distro with automount off (read on a real PC): its own driver
    /// share and tmpfs folders, nothing of the PC.
    const WSL_OWN: &str = "none /mnt/wsl tmpfs rw,relatime 0 0\n\
        drivers /usr/lib/wsl/drivers 9p ro,nosuid,nodev,noatime,aname=drivers;fmask=222;dmask=222,cache=0x5,access=client,msize=65536,trans=fd,rfd=8,wfd=8 0 0\n\
        none /mnt/wslg tmpfs rw,relatime 0 0\n\
        /dev/sdd /mnt/wslg/distro ext4 ro,relatime,discard,errors=remount-ro,data=ordered 0 0";
    /// The same PC's C: drive as automount mounts it.
    const WSL_C: &str = "C:\\134 /mnt/c 9p rw,noatime,aname=drvfs;path=C:\\;uid=1000;gid=1000;symlinkroot=/mnt/,cache=0x5,access=client,msize=65536,trans=fd,rfd=6,wfd=6 0 0";

    #[test]
    fn a_machine_script_travels_as_one_quoted_word() {
        let script = hide_drives_script();
        let args = podman_ssh_args("uefn-ducky-1a2b3c4d-k8s", true, &script);
        assert_eq!(&args[..6], ["machine", "ssh", "uefn-ducky-1a2b3c4d-k8s", "sudo", "sh", "-c"]);
        assert_eq!(args.len(), 7, "the whole script is one argument");
        assert_eq!(args[6], wsl::quote(&script));
        assert!(args[6].starts_with("'set -e; ") && args[6].ends_with("echo ducky-k8s-hidden'"), "{}", args[6]);
        // The drive check's own quotes survive the remote shell.
        let check = podman_ssh_args("m", false, &drive_check_script());
        assert_eq!(&check[..5], ["machine", "ssh", "m", "sh", "-c"]);
        assert_eq!(check[5], wsl::quote(&drive_check_script()));
    }

    #[test]
    fn the_drive_check_passes_wsls_own_driver_share_and_refuses_any_drive() {
        let check = drive_check_script();
        assert!(check.contains("/proc/mounts") && check.contains("/mnt/c /Users"));
        let said = |mounts: &str, listed: &str| drives_hidden(&Ok(format!("{mounts}\n{LISTED}\n{listed}")));
        assert!(said(WSL_OWN, ""), "WSL's own driver share is no drive");
        assert!(!said(&format!("{WSL_OWN}\n{WSL_C}"), ""), "C: mounted");
        for drive in [
            "D: /mnt/d drvfs rw 0 0",
            "x /data 9p rw,aname=drvfs;path=E:\\ 0 0",
            "mount0 /Users virtiofs rw 0 0",
            "share /home/me/pc 9p rw,trans=virtio 0 0",
            "me@pc:/ /mnt/pc fuse.sshfs rw 0 0",
            "drivers /usr/lib/wsl/drivers 9p rw,aname=drivers; 0 0",
            "tmp /mnt/e tmpfs rw 0 0",
        ] {
            assert!(!said(&format!("{WSL_OWN}\n{drive}"), ""), "{drive}");
        }
        assert!(!said(WSL_OWN, "Windows\nUsers\n"), "something in /mnt/c or /Users");
        assert!(!drives_hidden(&Ok(WSL_OWN.to_string())), "no marker: the check didn't finish");
        assert!(!drives_hidden(&Ok(String::new())));
        assert!(!drives_hidden(&Err("ssh: exit 255".into())));
    }

    #[tokio::test]
    async fn a_machine_that_shows_the_pcs_drives_is_refused() {
        let fake = Arc::new(Fake { shows_drives: true, ..Fake::default() });
        let machine = ClusterMachine::new(fake.clone());
        let answer = machine.ensure().await;
        assert_eq!(answer["ok"], false);
        let error = answer["error"].as_str().unwrap();
        assert!(error.starts_with("A real cluster isn't available on this PC: ") && error.contains("can still see the PC's drives"), "{error}");
        assert!(error.ends_with("Use sandbox_kube_apply."));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1, "a machine that shows the drives is stopped");
        assert!(!machine.is_up());
        // A WSL update turning automount back on is caught on the next setup too.
        let answer = machine.ensure().await;
        assert_eq!(answer["ok"], false);
        assert_eq!(fake.creates.load(Ordering::SeqCst), 2, "the refused machine was removed, not kept");
    }

    #[tokio::test]
    async fn a_cluster_machine_that_shows_drives_or_has_no_bridge_is_removed_and_refused() {
        for (shows_drives, no_bridge, said) in [(true, false, "can still see the PC's drives"), (false, true, "can't make kind's bridge network (netavark")] {
            let fake = Arc::new(Fake { shows_drives, no_bridge, ..Fake::default() });
            let machine = ClusterMachine::new(fake.clone());
            let answer = machine.ensure().await;
            let error = answer["error"].as_str().unwrap();
            assert_eq!(answer["ok"], false);
            assert!(error.starts_with("A real cluster isn't available on this PC: ") && error.contains(said) && error.ends_with("Use sandbox_kube_apply."), "{error}");
            assert_eq!(fake.removes.load(Ordering::SeqCst), 1);
            assert!(!fake.made.load(Ordering::SeqCst) && !machine.is_up());
        }
        assert!(BRIDGE_CHECK.contains("podman network create") && BRIDGE_CHECK.ends_with("echo ducky-bridge-ok"));
    }

    #[tokio::test]
    async fn an_old_wsl_is_refused_before_anything_is_made() {
        let fake = Arc::new(Fake { old_wsl: true, ..Fake::default() });
        let answer = ClusterMachine::new(fake.clone()).ensure().await;
        assert_eq!(
            answer["error"],
            "A real cluster needs WSL 2.7.5 or later (this PC has 2.5.7). Update WSL in the Sandbox tab, or use sandbox_kube_apply."
        );
        assert_eq!(fake.touched(), 0, "nothing downloaded, made or started");
    }

    #[tokio::test]
    async fn windows_arm64_is_refused() {
        let fake = Arc::new(Fake { arm: true, ..Fake::default() });
        let answer = ClusterMachine::new(fake.clone()).ensure().await;
        assert_eq!(answer["error"], WINDOWS_ARM64);
        assert_eq!(WINDOWS_ARM64, "A real cluster isn't available on Windows ARM64 yet. Use sandbox_kube_apply.");
        assert_eq!(fake.touched(), 0);
    }

    #[test]
    fn no_rootless_cluster_machine_on_windows() {
        assert!(windows_init_args("uefn-ducky-1a2b3c4d-k8s").contains(&"--rootful".to_string()));
        // The only `machine init` in this file is the rootful one: no rootless fallback.
        let source = include_str!("cluster.rs");
        let init = ["\"machine\", \"init\""].concat();
        assert_eq!(source.matches(&init).count(), 2, "windows_init_args and its test only");
        assert!(source.contains("windows_init_args(&self.name())"));
    }

    #[tokio::test]
    async fn a_small_pc_is_refused_with_the_reason() {
        assert_eq!(refusal(&facts(Os::Linux, Arch::X64, 4)).as_deref(), Some(SMALL_PC));
        assert_eq!(refusal(&facts(Os::Macos, Arch::Arm64, 16)), None);
        let mut unknown = facts(Os::Linux, Arch::X64, 0);
        assert_eq!(refusal(&unknown), None, "unknown memory never refuses");
        unknown.memory_bytes = 7 * GB + 800 * 1024 * 1024;
        assert_eq!(refusal(&unknown), None, "an 8 GB PC's usable RAM passes");
        let mut unknown_wsl = facts(Os::Windows, Arch::X64, 16);
        unknown_wsl.wsl_version = None;
        assert!(refusal(&unknown_wsl).unwrap().contains("(this PC has an unknown version)"));
        let mut no_wsl = facts(Os::Windows, Arch::X64, 16);
        no_wsl.wsl_reason = Some("Update WSL: run wsl --update.".into());
        assert!(refusal(&no_wsl).unwrap().starts_with("A real cluster isn't available on this PC: WSL isn't ready"));
        let fake = Arc::new(Fake { small: true, ..Fake::default() });
        let answer = ClusterMachine::new(fake.clone()).ensure().await;
        assert_eq!((answer["ok"].clone(), answer["error"].clone()), (json!(false), json!(SMALL_PC)));
        assert_eq!(fake.tool_calls.load(Ordering::SeqCst) + fake.creates.load(Ordering::SeqCst), 0, "nothing downloaded or made");
    }

    #[test]
    fn the_macs_cluster_tools_are_the_pinned_linux_builds_checked_in_the_vm() {
        for arch in [Arch::X64, Arch::Arm64] {
            let tools = guest_tools(arch).unwrap();
            for (path, name) in [(&tools.kind, "kind"), (&tools.kubectl, "kubectl"), (&tools.helm, "helm")] {
                let path = path.to_string_lossy();
                assert!(path.starts_with(&format!("{GUEST_ROOT}/tools/")) && path.ends_with(&format!("/{name}")), "{path}");
            }
            let script = guest_tools_script(arch).unwrap();
            for row in kind::TOOLS.iter().filter(|row| row.os == Os::Linux && row.arch == arch) {
                assert!(script.contains(row.url) && script.contains(row.sha256), "{} {:?} is pinned", row.name, arch);
            }
            assert_eq!(script.matches("sha256sum -c -").count(), 3, "every download is hash-checked");
            assert_eq!(script.matches("curl ").count(), 3);
            assert!(!script.contains("darwin") && !script.contains("windows"), "only Linux builds run in the VM");
            assert!(script.contains("tar -xzf") && script.starts_with("set -e") && script.ends_with(&format!("echo {GUEST_TOOLS_OK}")));
        }
    }

    #[test]
    fn a_guest_call_keeps_kubeconfigs_in_the_vm_and_copies_files_for_one_call() {
        let (kube, boxes) = (Path::new("/d/data/k8s"), Path::new("/d/sandboxes"));
        let tools = guest_tools(Arch::Arm64).unwrap();
        let words = |list: &[&str]| -> Vec<String> { list.iter().map(|w| w.to_string()).collect() };
        let at = |p: PathBuf| p.to_string_lossy().into_owned();
        let (config, kubeconfig) = (at(kube.join("c1.kind.yaml")), at(kube.join("c1.kubeconfig")));
        let stage = format!("{GUEST_STAGE}/id1");

        // kind's create: the config goes in for this call, the kubeconfig is made in the VM and comes back.
        let create = guest_call(&tools.kind, &words(&["create", "cluster", "--name", "c1", "--image", kind::NODE_IMAGE, "--config", &config, "--kubeconfig", &kubeconfig]), kube, boxes, "id1");
        assert_eq!(create.argv[0], tools.kind.to_string_lossy());
        assert_eq!(create.argv[6], kind::NODE_IMAGE, "other words pass as given");
        assert_eq!(create.argv[8], format!("{stage}/in/0/c1.kind.yaml"));
        assert_eq!(create.argv[10], format!("{GUEST_ROOT}/kube/c1.kubeconfig"));
        assert_eq!(create.inputs, vec![(kube.join("c1.kind.yaml"), format!("{stage}/in/0"))]);
        assert_eq!(create.outputs, vec![(format!("{GUEST_ROOT}/kube/c1.kubeconfig"), format!("{stage}/out/0"), kube.join("c1.kubeconfig"))]);
        assert!(create.staged() && create.removes.is_empty());
        let script = create.script();
        assert!(script.contains("export KIND_EXPERIMENTAL_PROVIDER=podman") && script.contains(&format!("HELM_DATA_HOME='{GUEST_ROOT}/helm/data'")), "{script}");
        assert!(script.contains(&format!("if [ $code -eq 0 ]; then mkdir -p '{stage}/out'; cp '{GUEST_ROOT}/kube/c1.kubeconfig' '{stage}/out/0'")), "{script}");
        assert!(script.contains("chmod 600") && script.ends_with("exit $code"), "the tool's own status, the copy readable by the guest user only");

        // kubectl with Ducky's kubeconfig and a checked sandbox file (both spellings of -f).
        let file = at(boxes.join("box").join("work").join("a.yaml"));
        let apply = guest_call(&tools.kubectl, &words(&["--kubeconfig", &kubeconfig, "apply", "-f", &file]), kube, boxes, "id1");
        assert_eq!(apply.argv[2], format!("{GUEST_ROOT}/kube/c1.kubeconfig"));
        assert_eq!(apply.argv[5], format!("{stage}/in/0/a.yaml"));
        assert!(apply.outputs.is_empty() && apply.removes.is_empty(), "kubectl never copies a kubeconfig back");
        let inline = guest_call(&tools.kubectl, &words(&["apply", &format!("-f={file}")]), kube, boxes, "id1");
        assert_eq!(inline.argv[2], format!("-f={stage}/in/0/a.yaml"));
        assert_eq!(inline.inputs.len(), 1);

        // A plain command crosses nothing; a raw API path is no file.
        let raw = guest_call(&tools.kubectl, &words(&["--kubeconfig", &kubeconfig, "get", "--raw", "/api/v1/namespaces"]), kube, boxes, "id1");
        assert!(!raw.staged() && raw.argv[5] == "/api/v1/namespaces");
        assert!(!raw.script().contains("if [ $code"), "nothing to do after it");

        // kind's delete takes the VM's kubeconfig; the load's archive goes in.
        let delete = guest_call(&tools.kind, &words(&["delete", "cluster", "--name", "c1", "--kubeconfig", &kubeconfig]), kube, boxes, "id1");
        assert_eq!(delete.removes, vec![format!("{GUEST_ROOT}/kube/c1.kubeconfig")]);
        assert!(!delete.staged());
        let archive = at(kube.join("load").join("c1-x.tar"));
        let load = guest_call(&tools.kind, &words(&["load", "image-archive", &archive, "--name", "c1"]), kube, boxes, "id1");
        assert_eq!(load.inputs, vec![(kube.join("load").join("c1-x.tar"), format!("{stage}/in/0"))]);
        assert_eq!(load.argv[3], format!("{stage}/in/0/c1-x.tar"));
    }

    #[test]
    fn the_macs_cluster_calls_add_no_mount_and_never_refuse_as_unset() {
        let argv: Vec<String> = ["podman", "stop", "n1"].map(String::from).into();
        assert_eq!(lima_shell_args(LIMA_INSTANCE, true, &argv), ["shell", "--workdir", "/", "ducky-k8s", "sudo", "podman", "stop", "n1"]);
        let (save, copy, gone) = lima_save_args("ducky-0123", "ducky-b852d893/web:1", Path::new("/d/data/k8s/load/c1-x.tar"), "id1");
        assert_eq!(save, ["shell", "--workdir", "/", "ducky-0123", "podman", "save", "--format", "docker-archive", "-o", "/tmp/ducky-load-id1.tar", "ducky-b852d893/web:1"]);
        assert_eq!(copy, ["copy".to_string(), "ducky-0123:/tmp/ducky-load-id1.tar".into(), Path::new("/d/data/k8s/load/c1-x.tar").to_string_lossy().into_owned()]);
        assert_eq!(gone, ["shell", "--workdir", "/", "ducky-0123", "rm", "-f", "/tmp/ducky-load-id1.tar"]);
        let source = code();
        assert!(!source.contains(&["MAC", "_KIND"].concat()), "every Mac arm is built");
        assert!(!source.contains("\"--mount=") && !source.contains("\"--set"), "neither VM gets a mount");
        assert!(source.contains("super::macos::block_host(LIMA_INSTANCE)"), "the guest firewall comes before the cluster");
    }

    /// The real Lima arms against a stand-in `limactl` that logs its words.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_mac_arms_run_in_the_cluster_vm_through_limactl() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let (fake, log) = (dir.join("limactl"), dir.join("log"));
        std::fs::write(&fake, format!("#!/bin/sh\nprintf '%s|' \"$@\" >> '{}'\necho >> '{}'\n", log.display(), log.display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = RealHost { driver: Mutex::new(Some(Driver::Lima { limactl: fake, home: dir.join("lima") })), name: Mutex::new(LIMA_INSTANCE.into()) };
        let lines = || std::fs::read_to_string(&log).unwrap_or_default().lines().map(String::from).collect::<Vec<_>>();
        assert!(host.runs_kind().is_ok());
        host.node("stop", "c1-control-plane").await.unwrap();
        host.network_rm(KIND_NETWORK).await.unwrap();
        host.limit_node("c1-control-plane", CLUSTER_SHARE).await.unwrap();
        assert_eq!(
            lines(),
            [
                "shell|--workdir|/|ducky-k8s|sudo|podman|stop|c1-control-plane|",
                "shell|--workdir|/|ducky-k8s|sudo|podman|network|rm|kind|",
                "shell|--workdir|/|ducky-k8s|sudo|podman|update|--memory|2048m|--cpus|1|c1-control-plane|",
            ]
        );
        let tools = host.tools().await.unwrap();
        assert!(tools.kubectl.starts_with(GUEST_ROOT));
        let kubeconfig = crate::app_data_dir().join("k8s").join("c1.kubeconfig").to_string_lossy().into_owned();
        host.tool(&tools.kubectl, &["--kubeconfig".into(), kubeconfig, "get".into(), "pods".into()], 30).await.unwrap();
        let all = std::fs::read_to_string(&log).unwrap();
        assert!(all.contains(&format!("shell|--workdir|/|ducky-k8s|sudo|sh|-c|mkdir -p '{GUEST_ROOT}/kube'")), "{all}");
        assert!(all.contains(&format!("'{}' '--kubeconfig' '{GUEST_ROOT}/kube/c1.kubeconfig' 'get' 'pods'; code=$?", tools.kubectl.display())), "{all}");
        assert!(!all.contains("copy|"), "a plain command copies nothing: {all}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A stand-in `limactl` that logs its words; its first `start` makes the instance, says
    /// `fatal` and fails, every later call works.
    fn failing_once(dir: &Path, fatal: &str) -> (RealHost, PathBuf) {
        let (log, tried, home) = (dir.join("log"), dir.join("tried"), dir.join("lima"));
        let instance = home.join(LIMA_INSTANCE);
        let (yaml, at) = (instance.join("lima.yaml"), |p: &Path| p.display().to_string());
        std::fs::create_dir_all(&home).unwrap();
        #[cfg(windows)]
        let fake = {
            let fake = dir.join("limactl.cmd");
            let text = format!(
                "@echo off\r\necho %*>>\"{}\"\r\nif not \"%~1\"==\"start\" exit /b 0\r\nif exist \"{tried}\" exit /b 0\r\necho x>\"{tried}\"\r\nmkdir \"{}\"\r\necho x>\"{}\"\r\necho {fatal} 1>&2\r\nexit /b 1\r\n",
                at(&log), at(&instance), at(&yaml), tried = at(&tried)
            );
            std::fs::write(&fake, text).unwrap();
            fake
        };
        #[cfg(unix)]
        let fake = {
            use std::os::unix::fs::PermissionsExt;
            let fake = dir.join("limactl");
            let text = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1\" = start ] || exit 0\n[ -f '{tried}' ] && exit 0\necho x > '{tried}'\nmkdir -p '{}'\necho x > '{}'\necho '{fatal}' >&2\nexit 1\n",
                at(&log), at(&instance), at(&yaml), tried = at(&tried)
            );
            std::fs::write(&fake, text).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            fake
        };
        (RealHost { driver: Mutex::new(Some(Driver::Lima { limactl: fake, home })), name: Mutex::new(LIMA_INSTANCE.into()) }, log)
    }

    #[tokio::test]
    async fn a_cluster_vm_that_never_answered_is_stopped_and_started_once_more() {
        let calls = |log: &Path| -> Vec<String> { std::fs::read_to_string(log).unwrap().lines().map(|l| l.replace('"', "").trim().to_string()).collect() };
        let dir = scratch();
        let (host, log) = failing_once(&dir, "level=fatal msg=did not receive an event with the `running` status");
        host.lima_up().await.expect("the second start works");
        let said = calls(&log);
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(said[0].starts_with("start --tty=false --name=ducky-k8s"), "{said:?}");
        assert_eq!(said[1..], ["stop --force ducky-k8s", "start --tty=false ducky-k8s"], "stopped first, and never made twice");
        let _ = std::fs::remove_dir_all(dir);

        // A bad setting is no reason to try again, but its half-started VM is not left either.
        let dir = scratch();
        let (host, log) = failing_once(&dir, "level=fatal msg=field vmType must be one of qemu, vz");
        assert!(host.lima_up().await.unwrap_err().contains("must be one of"));
        let said = calls(&log);
        assert_eq!((said.len(), said[1].as_str()), (2, "stop --force ducky-k8s"), "{said:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_wsl_version_is_read_in_any_language() {
        assert_eq!(parse_wsl_version("WSL version: 2.5.7.0\nKernel version: 6.6.87.1-1\n"), Some((2, 5, 7)));
        assert_eq!(parse_wsl_version("WSL-Version: 2.7.5.0\n"), Some((2, 7, 5)));
        assert_eq!(parse_wsl_version("\n  Version de WSL : 2.10.1.0"), Some((2, 10, 1)));
        assert_eq!(parse_wsl_version("Invalid command line option"), None);
        assert!((2, 10, 1) >= MIN_WSL_ROOTFUL && (2, 7, 4) < MIN_WSL_ROOTFUL);
    }

    #[tokio::test]
    async fn two_callers_set_the_machine_up_once() {
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::new(fake.clone());
        let (one, two) = tokio::join!(machine.ensure(), machine.ensure());
        let answers = [one, two];
        assert_eq!(answers.iter().filter(|a| a["ok"] == true).count(), 1, "{answers:?}");
        assert!(answers.iter().any(|a| a["setting_up"] == true && a["error"] == SETTING_UP), "{answers:?}");
        let again = machine.ensure().await;
        assert_eq!((again["ok"].clone(), again["already"].clone()), (json!(true), json!(true)));
        assert_eq!(fake.creates.load(Ordering::SeqCst), 1);
        assert_eq!(again["machine"], "uefn-ducky-1a2b3c4d-k8s");
    }

    #[tokio::test]
    async fn the_machine_stops_after_ten_idle_minutes() {
        let fake = Arc::new(Fake::default());
        let machine = ClusterMachine::new(fake.clone());
        assert_eq!(machine.ensure().await["ok"], true);
        let now = Instant::now();
        assert!(!machine.idle_expired(now + IDLE_STOP - Duration::from_secs(1)));
        machine.cluster_started();
        assert!(!machine.stop_if_idle(Instant::now() + IDLE_STOP * 2).await, "a running cluster keeps it up");
        machine.cluster_stopped();
        assert!(machine.stop_if_idle(Instant::now() + IDLE_STOP).await);
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        assert!(!machine.is_up());
        machine.stop().await.unwrap();
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1, "shutdown of a stopped machine does nothing");
    }

    #[tokio::test]
    async fn a_close_leaves_an_idle_cluster_machine_to_the_helper_and_a_busy_one_on() {
        let machine = ClusterMachine::with_dir(Arc::new(Fake::default()), scratch());
        assert!(!machine.free_at_close(), "never brought up: nothing to stop");
        assert_eq!(machine.ensure().await["ok"], true);
        // No idle time at a close: up with no cluster is enough.
        assert!(machine.free_at_close());
        machine.cluster_started();
        assert!(!machine.free_at_close(), "a running cluster keeps it on");
        machine.cluster_stopped();
        let setting_up = machine.busy.lock().await;
        assert!(!machine.free_at_close(), "a setup in flight is left alone, never waited for");
        drop(setting_up);
        machine.stop().await.unwrap();
        assert!(!machine.free_at_close(), "its idle stop came first");
    }

    /// The helper after a close, a Ducky that has the machine up beside it, and one opened in the
    /// middle of the stop.
    #[tokio::test]
    async fn the_helper_stops_a_machine_nobody_has_up_and_a_start_waits_for_that() {
        let (fake, dir) = (Arc::new(Fake { stop_ms: 600, ..Fake::default() }), scratch());
        let ducky = || ClusterMachine::with_dir(fake.clone(), dir.clone());
        let (first, helper) = (ducky(), ducky());
        assert_eq!(first.ensure().await["ok"], true);
        assert_eq!(first.ensure().await["ok"], true, "its share is taken once");
        assert_eq!(helper.stop_free().await, Answer::Kept("another Ducky uses it".into()));
        // That Ducky is gone (the OS drops its share), but a cluster still runs on the machine.
        drop(first);
        *fake.nodes_up.lock().unwrap() = "4f1c2d\n".into();
        assert_eq!(helper.stop_free().await, Answer::Kept("a cluster runs on it".into()));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        fake.nodes_up.lock().unwrap().clear();
        let next = ducky();
        let opened_again = async {
            while !fake.stopping.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            next.ensure().await
        };
        let (stopped, up) = tokio::join!(helper.stop_free(), opened_again);
        assert_eq!((stopped, up["ok"].clone()), (Answer::Stopped, json!(true)));
        assert!(!fake.started_mid_stop.load(Ordering::SeqCst), "the start waited until the machine was off");
        // Its own idle stop gives the share back.
        next.stop().await.unwrap();
        assert_eq!(helper.stop_free().await, Answer::Stopped);
    }

    /// The idle stop only happens if something looks: the watch starts with the machine itself,
    /// whichever caller brought it up. Before, only an entry nothing called started it, and
    /// an idle machine never stopped.
    #[test]
    fn every_start_of_the_machine_starts_its_idle_watch() {
        let source = include_str!("cluster.rs");
        let code = &source[..source.find("\nmod tests {").unwrap()];
        let ensure = &code[code.find("    pub async fn ensure(&self) -> Value {").unwrap()..];
        let ensure = &ensure[..ensure.find("\n    }\n").unwrap()];
        let (up, watch) = (ensure.find("self.mark(true);").unwrap(), ensure.find("watch_idle();").unwrap());
        assert!(up < watch, "{ensure}");
        let watch = &code[code.find("fn watch_idle() {").unwrap()..];
        assert!(watch.contains("tokio::time::sleep(IDLE_LOOK).await;") && watch.contains("MACHINE.stop_if_idle(Instant::now()).await;"), "{watch}");
        assert!(watch.contains("new_current_thread()"), "a runtime of its own, not the caller's short-lived one");
        assert!(IDLE_LOOK < IDLE_STOP);
    }
}
