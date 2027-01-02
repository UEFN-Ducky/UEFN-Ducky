//! Ducky's Linux VM through Lima, with Podman inside: on macOS `vmType: vz`, on Linux
//! `vmType: qemu` with KVM. Macs without Seatbelt walls (macOS 13-14) run their sandboxes
//! there, and every Mac and Linux PC runs its containers there, never on the PC's own engine.
//! Podman's own Mac installer is Apple silicon only; Lima also runs on Intel. The OS
//! differences are data: the pinned tarball ([`MANIFESTS`]), the VM type ([`vm_type`]), where
//! the PC's addresses are read ([`block_host_with`]) and the DNS hole ([`host_block_rules_for`]).
//! Linux's own host checks (KVM, QEMU) are `vm::kvm`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};

use super::super::runtimes::{self, Arch, Kind, Manifest, Os};
use super::super::{paths, slow_vm};
use super::engine::MachineOptions;

pub const LIMA_VERSION: &str = "2.3.1";

/// Lima's release tarballs, checked against the release's `SHA256SUMS`. Linux's build uses
/// the PC's own QEMU (`vm::kvm` checks it is there); every build unpacks to one folder name.
pub const MANIFESTS: [Manifest; 4] = [
    Manifest {
        name: "lima",
        version: LIMA_VERSION,
        os: Os::Macos,
        arch: Arch::Arm64,
        kind: Kind::Tar,
        url: "https://github.com/lima-vm/lima/releases/download/v2.3.1/lima-2.3.1-Darwin-arm64.tar.gz",
        sha256: "79d2b6c357cfd1c4a93ead440d7f545c5b5e159d1c2090c4a2b418cfa4198bc1",
        folder: "lima-2.3.1",
        strip: "",
        check: "bin/limactl",
    },
    Manifest {
        name: "lima",
        version: LIMA_VERSION,
        os: Os::Macos,
        arch: Arch::X64,
        kind: Kind::Tar,
        url: "https://github.com/lima-vm/lima/releases/download/v2.3.1/lima-2.3.1-Darwin-x86_64.tar.gz",
        sha256: "56a2c9f6a78267d333ebd48da3e254898dc5dce81eb16757e8908404de909baf",
        folder: "lima-2.3.1",
        strip: "",
        check: "bin/limactl",
    },
    Manifest {
        name: "lima",
        version: LIMA_VERSION,
        os: Os::Linux,
        arch: Arch::X64,
        kind: Kind::Tar,
        url: "https://github.com/lima-vm/lima/releases/download/v2.3.1/lima-2.3.1-Linux-x86_64.tar.gz",
        sha256: "7689effbf7725295236084c620d8f6c53e3a5a8d262f14c92fd2e19459e51f13",
        folder: "lima-2.3.1",
        strip: "",
        check: "bin/limactl",
    },
    Manifest {
        name: "lima",
        version: LIMA_VERSION,
        os: Os::Linux,
        arch: Arch::Arm64,
        kind: Kind::Tar,
        url: "https://github.com/lima-vm/lima/releases/download/v2.3.1/lima-2.3.1-Linux-aarch64.tar.gz",
        sha256: "95860913c46c8e6be92c56fa12e878fd81d37f072edae4456bde10433146e1fc",
        folder: "lima-2.3.1",
        strip: "",
        check: "bin/limactl",
    },
];

/// A machine name for this file's tests. The engine names the real one (`engine::machine_name`).
#[cfg(test)]
const INSTANCE: &str = "ducky";

/// The pinned Lima build's folder under the tools folder (both CPUs' builds share its name).
pub fn lima_folder_in(tools_root: &Path) -> PathBuf {
    tools_root.join(MANIFESTS[0].folder)
}

/// Ducky's own `limactl` under the tools folder: the one place every caller takes it from.
/// Never a `limactl` on PATH. The file is only there after [`setup_lima`] downloaded it.
pub fn limactl_in(tools_root: &Path) -> PathBuf {
    lima_folder_in(tools_root).join("bin").join("limactl")
}

/// What a call that only looks answers when Lima was never downloaded.
pub const NOT_SET_UP: &str = "Ducky's Linux VM isn't set up on this computer. Set it up from the sandbox tab first.";

/// `limactl` under `tools_root`, downloaded first when it is missing: `download` is the
/// pinned, hash-checked install of the `lima` manifest, passed in so a test can fake it. Only the VM's set-up calls this. A failed download answers the host and why.
async fn lima_in<F, Fut>(tools_root: &Path, download: F) -> Result<PathBuf, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Value>,
{
    let limactl = limactl_in(tools_root);
    let there = |at: PathBuf| async move { tokio::fs::metadata(&at).await.is_ok_and(|meta| meta.is_file()) };
    if there(limactl.clone()).await {
        return Ok(limactl);
    }
    let got = download().await;
    if got["ok"] != true {
        let host = MANIFESTS[0].url.split('/').nth(2).unwrap_or(MANIFESTS[0].url);
        let why = got["error"].as_str().unwrap_or("no reason given");
        let why = why.strip_prefix("Setting up lima failed: ").unwrap_or(why);
        return Err(format!("Lima {LIMA_VERSION} could not be downloaded from {host}: {why}"));
    }
    if !there(limactl.clone()).await {
        return Err(format!("Lima {LIMA_VERSION} was downloaded, but {} is not there", limactl.display()));
    }
    Ok(limactl)
}
const TEMPLATE: &str = include_str!("../lima.yaml");
const CPUS: u32 = 2;
/// Test-only: CI runners with fewer cores start the VM smaller (S9.17).
pub const CPU_OVERRIDE_ENV: &str = "DUCKY_TEST_VM_CPUS";
/// macOS `sun_path` is 104 bytes, terminator included.
const SOCKET_LIMIT: usize = 104;
/// Lima's longest socket under its home: `<home>/<instance>/sock/podman.sock`.
const LONGEST_SOCKET: &str = "sock/podman.sock";

/// `LIMA_HOME` under `home`: short on purpose, never under `Application Support`, so Lima's
/// sockets stay inside the 104-byte limit.
pub fn lima_home_in(home: &Path) -> PathBuf {
    home.join(".ducky-lima")
}

/// `LIMA_HOME` for this Mac's account: under the account's own home folder (the user
/// database's), never `$HOME`, so every Ducky process of one account finds the same machines,
/// whatever `HOME` it was given (a test child, the CLI, the app). The one place it is decided.
pub fn lima_home() -> PathBuf {
    lima_home_in(&home_for_lima(account_home(), std::env::var_os("HOME").map(PathBuf::from)))
}

/// The account's home; `$HOME` only when the user database has no entry, then `/tmp`.
fn home_for_lima(account: Option<PathBuf>, env_home: Option<PathBuf>) -> PathBuf {
    account.filter(|p| p.is_absolute()).or_else(|| env_home.filter(|p| p.is_absolute())).unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// This account's home folder from the user database (`getpwuid_r`), not the environment.
#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: an all-zero `passwd` is a valid out-value; getpwuid_r fills it or leaves `found` null.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: every pointer is to a live local; `buf.len()` is its real size.
    let rc = unsafe { libc::getpwuid_r(libc::getuid(), &mut entry, buf.as_mut_ptr(), buf.len(), &mut found) };
    if rc != 0 || found.is_null() || entry.pw_dir.is_null() {
        return None;
    }
    // SAFETY: `pw_dir` points into `buf`, NUL-terminated by getpwuid_r, and `buf` still lives.
    let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())))
}

#[cfg(not(unix))]
fn account_home() -> Option<PathBuf> {
    None
}

/// The longest socket path Lima makes for `instance` under `lima_home`.
pub fn longest_socket(lima_home: &Path, instance: &str) -> PathBuf {
    lima_home.join(instance).join(LONGEST_SOCKET)
}

pub fn socket_fits(lima_home: &Path, instance: &str) -> bool {
    longest_socket(lima_home, instance).as_os_str().len() < SOCKET_LIMIT
}

fn cpus(override_value: Option<&str>) -> u32 {
    override_value.and_then(|value| value.trim().parse::<u32>().ok()).filter(|count| (1..=CPUS).contains(count)).unwrap_or(CPUS)
}

/// Lima's VM type on macOS: Apple's Virtualization framework.
pub const VZ: &str = "vz";
/// Lima's VM type on Linux: QEMU, accelerated by KVM (`vm::kvm` refuses a PC without it).
pub const QEMU: &str = "qemu";

/// This computer's Lima VM type: `qemu` on Linux, `vz` on macOS.
pub fn vm_type() -> &'static str {
    if cfg!(target_os = "linux") { QEMU } else { VZ }
}

/// The instance's `lima.yaml` for this computer ([`vm_type`]).
pub fn render(sandboxes: &Path, cpu_override: Option<&str>, options: &MachineOptions) -> String {
    render_as(vm_type(), sandboxes, cpu_override, options)
}

/// The template's `networkOpts` block: Lima takes `hostLoopback` for `vz` only ("not supported
/// for vmType: qemu", seen live on Lima 2.3.1); on QEMU the guest firewall closes the gateway.
const HOST_LOOPBACK: &str = "networkOpts:\n  # The guest cannot reach the PC's loopback services through host.lima.internal.\n  hostLoopback: false\n";

/// [`TEMPLATE`] for `vm_type`, with the sandboxes folder as its one mount.
pub fn render_as(vm_type: &str, sandboxes: &Path, cpu_override: Option<&str>, options: &MachineOptions) -> String {
    // A JSON string is a valid YAML double-quoted scalar: spaces and quotes stay safe.
    let location = Value::String(sandboxes.to_string_lossy().into_owned()).to_string();
    let text = TEMPLATE.replace("@SANDBOXES@", &location).replace("@CPUS@", &cpus(cpu_override).to_string()).replace("@DISK@", &options.disk_gb.to_string()).replace("@VMTYPE@", vm_type);
    if vm_type == VZ { text } else { text.replace(HOST_LOOPBACK, "") }
}

/// Start (first time: download Lima, then create) Ducky's Lima VM `name`. macOS and Linux
/// only; on Linux the caller checked KVM and QEMU first (`engine::state_from`).
pub async fn setup_lima(name: &str) -> Value {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return json!({"ok": false, "error": "Lima is Ducky's VM on macOS and Linux only"});
    }
    let home = lima_home();
    if !socket_fits(&home, name) {
        return json!({"ok": false, "error": format!("{} is too long for Lima's sockets ({SOCKET_LIMIT} bytes)", longest_socket(&home, name).display())});
    }
    let tools = paths::tools_root();
    let limactl = match lima_in(&tools, || runtimes::setup_pinned("lima")).await {
        Ok(limactl) => limactl,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    let folder = lima_folder_in(&tools);
    let (yaml, existing) = (home.join(format!("{name}.yaml")), home.join(name).join("lima.yaml"));
    let text = slow_vm::tune(render(&paths::root(), std::env::var(CPU_OVERRIDE_ENV).ok().as_deref(), &MachineOptions::this_ducky()));
    let (at, quarantined, sandboxes) = (yaml.clone(), folder.clone(), paths::root());
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let prepared = tokio::task::spawn_blocking(move || {
        // Gatekeeper only asks about quarantined files; Ducky's own download has none, but clear it if present.
        if cfg!(target_os = "macos") {
            let _ = std::process::Command::new("/usr/bin/xattr").args(["-dr", "com.apple.quarantine"]).arg(&quarantined).stdin(Stdio::null()).output();
        }
        // The one mount must exist before `limactl start` (Lima warns, and the guest sees nothing).
        std::fs::create_dir_all(&sandboxes)
            .and_then(|()| std::fs::create_dir_all(at.parent().unwrap_or(Path::new("."))))
            .and_then(|()| std::fs::write(&at, text))
            .map(|()| existing.is_file())
    })
    .await
    .map_err(|error| error.to_string())
    .and_then(|done| done.map_err(|error| error.to_string()));
    let exists = match prepared {
        Ok(exists) => exists,
        Err(error) => return json!({"ok": false, "error": format!("could not write the Lima template: {error}")}),
    };
    let mut started = start_once(&limactl, &home, name, &yaml, exists).await;
    if started.as_ref().is_err_and(|error| transient_start(error)) {
        // One more try, as the Windows side retries its start: stop the half-started instance,
        // then start it again (it exists now). A second failure is the answer.
        stop_force(&limactl, &home, name).await;
        let exists = tokio::fs::metadata(home.join(name).join("lima.yaml")).await.is_ok_and(|meta| meta.is_file());
        started = start_once(&limactl, &home, name, &yaml, exists).await;
    }
    match started {
        Ok(()) => {
            let mut answer = json!({"ok": true, "vm": "lima", "name": name, "lima_home": home.to_string_lossy(), "version": LIMA_VERSION});
            merge(&mut answer, block_host_with(&limactl, &home, name).await);
            answer
        }
        Err(error) => json!({"ok": false, "error": error}),
    }
}

/// `limactl start`'s arguments. `yaml`: the template of a machine that does not exist yet; one
/// that does is started by its name with the settings it was made with, whatever was chosen since.
pub fn start_args(name: &str, yaml: Option<&Path>) -> Vec<String> {
    let mut args: Vec<String> = ["start", "--tty=false"].map(String::from).into();
    args.extend(slow_vm::start_args());
    match yaml {
        Some(yaml) => args.extend([format!("--name={name}"), yaml.to_string_lossy().into_owned()]),
        None => args.push(name.into()),
    }
    args
}

/// One `limactl start` of `name` (from `yaml` the first time): Ok, or the error to show.
async fn start_once(limactl: &Path, home: &Path, name: &str, yaml: &Path, exists: bool) -> Result<(), String> {
    let mut command = tokio::process::Command::new(limactl);
    command.env("LIMA_HOME", home).args(start_args(name, (!exists).then_some(yaml)));
    let limit = slow_vm::patience(Duration::from_secs(1800));
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    match tokio::time::timeout(limit, command.output()).await {
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => {
            let said = String::from_utf8_lossy(&out.stderr);
            let said = said.trim();
            if still_starting(said) && finishes_by_itself(limactl, home, name).await {
                return Ok(());
            }
            Err(format!("limactl start failed: {}", said.chars().skip(said.chars().count().saturating_sub(800)).collect::<String>()))
        }
        Ok(Err(error)) => Err(format!("limactl: {error}")),
        Err(_) => Err(format!("limactl start took longer than {} s", limit.as_secs())),
    }
}

/// Lima's last words when it stops watching a start after ten minutes.
const NOT_RUNNING_YET: &str = "did not receive an event with the `running` status";
/// How much longer a guest that answers may take for its first installation.
const FIRST_INSTALL: Duration = Duration::from_secs(1200);
/// How often [`finishes_within`] looks, and after how many looks without an answer it gives up.
const LOOK_EVERY: Duration = Duration::from_secs(5);
const SILENT_LOOKS: u32 = 3;
/// Run in the guest: did its boot scripts end, and is Podman there?
const BOOT_STATE: &str = "if [ ! -s /run/lima-boot-done ]; then echo busy; elif command -v podman >/dev/null 2>&1; then echo ready; else echo broken; fi";

/// `limactl start` gave up watching, which says nothing about the guest: Lima leaves it running.
pub fn still_starting(error: &str) -> bool {
    error.contains(NOT_RUNNING_YET)
}

/// After [`still_starting`]: true once the guest `name` has finished its first installation. A
/// slow Mac or a slow network needs more than Lima's ten minutes for it (10 to 15 minutes on an
/// Intel Mac with a one-CPU VM); stopped by force in the middle, it began again and could run
/// out of time twice. False soon when the guest is silent: that one needs a new start.
pub async fn finishes_by_itself(limactl: &Path, home: &Path, name: &str) -> bool {
    finishes_within(limactl, home, name, slow_vm::patience(FIRST_INSTALL), LOOK_EVERY).await
}

async fn finishes_within(limactl: &Path, home: &Path, name: &str, limit: Duration, every: Duration) -> bool {
    let until = tokio::time::Instant::now() + limit;
    let mut silent = 0;
    loop {
        match guest_sh(limactl, home, name, false, BOOT_STATE).await.as_deref().map(str::trim) {
            Ok("ready") => return true,
            Ok("busy") => silent = 0,
            Ok(_) => return false,
            Err(_) => silent += 1,
        }
        if silent == SILENT_LOOKS || tokio::time::Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(every).await;
    }
}

/// A start worth one more try: the guest never answered (Lima's SSH over vsock never came up,
/// `did not receive an event with the running status`), or the network cut the VM image's
/// download off. A bad setting fails at once and the same way twice, so it is not tried again.
pub fn transient_start(error: &str) -> bool {
    [NOT_RUNNING_YET, "to proxy for the vsock port", "failed to download `"].iter().any(|said| error.contains(said))
}

/// `limactl stop --force name`, best effort: the retry's own start says whether it worked.
async fn stop_force(limactl: &Path, home: &Path, name: &str) {
    let mut command = tokio::process::Command::new(limactl);
    command.env("LIMA_HOME", home).args(["stop", "--force", name]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
    let _ = tokio::time::timeout(Duration::from_secs(120), command.status()).await;
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(into), Value::Object(from)) = (into.as_object_mut(), from) {
        into.extend(from);
    }
}

/// `host.lima.internal`: Lima's user network maps it to the PC's 127.0.0.1. With `vmType: vz`
/// it is also the guest's only nameserver (Lima's `cidata`: `SlirpDNS = GatewayIP` for VZ), so
/// its port 53 stays open ([`DNS_PORT`]) and everything else to it is rejected. A QEMU guest's
/// nameserver is [`GUEST_DNS`], which Lima rewrites (DNAT) onto a random port of the gateway
/// (its host resolver): that, and no other port, passes (`--ctorigdst`).
pub const HOST_GATEWAY: &str = "192.168.5.2";
/// Lima's DNS inside a QEMU guest: never blocked.
pub const GUEST_DNS: &str = "192.168.5.3";
/// DNS on [`HOST_GATEWAY`], over UDP and TCP: Lima's own resolver, the one hole in the block.
pub const DNS_PORT: u16 = 53;
/// The guest chain holding every Mac address; flushed and refilled on each apply.
pub const HOST_CHAIN: &str = "DUCKY-HOST";
/// The host block's first step: iptables and ip6tables (Fedora's `iptables-nft`) are there.
pub const INSTALL_IPTABLES: &str = "command -v iptables >/dev/null 2>&1 && command -v ip6tables >/dev/null 2>&1 || dnf -y install --best iptables-nft";
/// `nft` for the home-network block (`windows::lan_script`), and the kernel parts its rules need.
pub const INSTALL_NFT: &str = "command -v nft >/dev/null 2>&1 || dnf -y install --best nftables";
/// How long a program of the guest's user may take to end when the machine stops. Podman's
/// network helper (`pasta`) sometimes ignores the stop signal, and Fedora then waits 45 s before
/// it ends it: a machine that switches itself off stayed on that much longer (seen live). A
/// container keeps its own stop time: Podman sets it on the container's scope. Written once, on a
/// machine made before this too; a failure is no reason to refuse the firewall below it.
pub const STOP_LIMIT: &str = r#"f=/etc/systemd/user.conf.d/50-ducky.conf; grep -qsx 'DefaultTimeoutStopSec=15s' $f || { mkdir -p ${f%/*} && printf '[Manager]\nDefaultTimeoutStopSec=15s\n' > $f && systemctl reload 'user@*.service'; } || true"#;
/// One apply at a time in the guest: every process that finds the VM ready re-applies the
/// block, and two at once flushed each other's chain between a refill and its read-back
/// (`ip6tables: Bad rule (does a matching rule exist in that chain?)`).
pub const ONE_APPLY: &str = "exec 9>/run/ducky-host-block.lock; if command -v flock >/dev/null 2>&1; then flock -w 120 9; fi";

/// The Mac's addresses worth blocking: no loopback (the port forwards land there, Mac side),
/// no unspecified or multicast, never the guest's DNS; sorted and without repeats.
fn blockable(addresses: &[std::net::IpAddr]) -> Vec<std::net::IpAddr> {
    let dns: std::net::IpAddr = GUEST_DNS.parse().expect("dns address");
    let mut out: Vec<std::net::IpAddr> = addresses.iter().copied().filter(|ip| !ip.is_loopback() && !ip.is_unspecified() && !ip.is_multicast() && *ip != dns).collect();
    out.sort();
    out.dedup();
    out
}

/// [`host_block_rules_for`] on a `vz` guest (the Mac's).
pub fn host_block_rules(addresses: &[std::net::IpAddr]) -> String {
    host_block_rules_for(VZ, addresses)
}

/// Root shell script for the guest: [`HOST_CHAIN`] (IPv4 and IPv6) is created once, hooked
/// first into OUTPUT and FORWARD once, then flushed and refilled with REJECTs for the gateway
/// and each of the PC's own addresses, so a changed list replaces the old one. A `vz` guest
/// keeps the gateway's port 53 open; a QEMU guest passes only replies to Lima's own SSH and
/// the DNS Lima rewrites from [`GUEST_DNS`] onto the gateway (seen live, Lima 2.3.1). Every rule is read back (`-C`) at the end: with
/// `set -e` a rule that isn't there fails the script, so `host_blocked` is never true on a
/// guest the rules did not reach.
pub fn host_block_rules_for(vm_type: &str, addresses: &[std::net::IpAddr]) -> String {
    // The guest image's provisioning installs iptables-nft; a VM made before that (or whose
    // install failed) gets it here. No iptables after this, no rules: the apply fails.
    let mut lines = vec!["set -e".to_string(), INSTALL_IPTABLES.to_string(), ONE_APPLY.to_string(), INSTALL_NFT.to_string(), super::windows::LAN_MODULES_SCRIPT.to_string(), super::windows::bridge_default_script(), STOP_LIMIT.to_string()];
    for table in ["iptables", "ip6tables"] {
        lines.push(format!("{table} -N {HOST_CHAIN} 2>/dev/null || true"));
        lines.push(format!("{table} -F {HOST_CHAIN}"));
        for chain in ["OUTPUT", "FORWARD"] {
            lines.push(format!("{table} -C {chain} -j {HOST_CHAIN} 2>/dev/null || {table} -I {chain} 1 -j {HOST_CHAIN}"));
        }
    }
    if vm_type == VZ {
        for proto in ["udp", "tcp"] {
            lines.push(format!("iptables -A {HOST_CHAIN} -d {HOST_GATEWAY} -p {proto} --dport {DNS_PORT} -j RETURN"));
        }
    } else {
        // QEMU's user network brings Lima's own SSH in from the gateway: its replies pass
        // (without them the VM never comes up). Lima rewrites the guest's DNS to GUEST_DNS:53
        // onto a port of the gateway: only that DNS passes. A new connection is refused.
        lines.push(format!("iptables -A {HOST_CHAIN} -d {HOST_GATEWAY} -m conntrack --ctstate ESTABLISHED,RELATED -j RETURN"));
        lines.push(format!("iptables -A {HOST_CHAIN} -d {HOST_GATEWAY} -m conntrack --ctorigdst {GUEST_DNS} --ctorigdstport {DNS_PORT} -j RETURN"));
    }
    let mut rejects = vec![("iptables", HOST_GATEWAY.to_string())];
    for ip in blockable(addresses) {
        rejects.push((if ip.is_ipv4() { "iptables" } else { "ip6tables" }, ip.to_string()));
    }
    for (table, ip) in &rejects {
        lines.push(format!("{table} -A {HOST_CHAIN} -d {ip} -j REJECT"));
    }
    // The read-back.
    for table in ["iptables", "ip6tables"] {
        for chain in ["OUTPUT", "FORWARD"] {
            lines.push(format!("{table} -C {chain} -j {HOST_CHAIN}"));
        }
    }
    for (table, ip) in &rejects {
        lines.push(format!("{table} -C {HOST_CHAIN} -d {ip} -j REJECT"));
    }
    lines.join("\n") + "\n"
}

/// The addresses in `ifconfig` output (`inet 192.168.1.20 netmask…`, `inet6 fe80::1%en0 …`).
pub fn ifconfig_addresses(text: &str) -> Vec<std::net::IpAddr> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            matches!(words.next(), Some("inet" | "inet6")).then(|| words.next()).flatten()
        })
        .filter_map(|word| word.split('%').next()?.parse().ok())
        .collect()
}

/// The VM status fields for one apply: `host_blocked` and why. A failure is never silent.
pub fn host_status(applied: Result<usize, String>) -> Value {
    match applied {
        Ok(count) => json!({"host_blocked": true, "host_block": format!("the gateway {HOST_GATEWAY} and {count} of this computer's own addresses are rejected")}),
        Err(error) => json!({"host_blocked": false, "host_block": format!("this computer's addresses are not blocked from the VM: {error}")}),
    }
}

/// Apply [`host_block_rules_for`] this computer's VM type for `addresses` as root in the guest
/// through `limactl shell`.
pub async fn apply_host_block(limactl: &Path, lima_home: &Path, name: &str, addresses: &[std::net::IpAddr]) -> Value {
    let script = host_block_rules_for(vm_type(), addresses);
    let applied = guest_sh(limactl, lima_home, name, true, &script).await.map(|_| blockable(addresses).len());
    let host = host_status(applied.map_err(|error| format!("the guest firewall refused the rules: {error}")));
    // The cluster's VM runs its containers as root: no rootless namespace to close there.
    if host["host_blocked"] != true || name == super::cluster::LIMA_INSTANCE {
        return host;
    }
    let lan = guest_sh(limactl, lima_home, name, false, &super::windows::lan_script()).await;
    super::windows::with_lan(host, lan.and_then(|said| super::windows::lan_closed(&said)))
}

/// `script` over stdin in the guest's shell, as root or as Lima's user (who runs Podman).
async fn guest_sh(limactl: &Path, lima_home: &Path, name: &str, root: bool, script: &str) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    let mut command = tokio::process::Command::new(limactl);
    command
        .env("LIMA_HOME", lima_home)
        .args(["shell", "--workdir", "/", name])
        .args(if root { &["sudo", "sh", "-s"][..] } else { &["sh", "-s"][..] })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let run = async {
        let mut child = command.spawn().map_err(|error| format!("limactl: {error}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(script.as_bytes()).await.map_err(|error| error.to_string())?;
        }
        let out = child.wait_with_output().await.map_err(|error| error.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let limit = slow_vm::patience(Duration::from_secs(60));
    tokio::time::timeout(limit, run).await.unwrap_or_else(|_| Err(format!("limactl shell took longer than {} s", limit.as_secs())))
}

/// Read this computer's current addresses (macOS `ifconfig`, Linux `ip -o addr`) and block
/// them (and the gateway) in the guest. No address list is no block: never a "ready".
async fn block_host_with(limactl: &Path, lima_home: &Path, name: &str) -> Value {
    let (program, args, parse): (PathBuf, &[&str], fn(&str) -> Vec<std::net::IpAddr>) = if cfg!(target_os = "linux") {
        match super::kvm::ip_program() {
            Some(ip) => (ip, &["-o", "addr", "show"], super::kvm::ip_addr_addresses),
            None => return host_status(Err(super::kvm::NO_IP.into())),
        }
    } else {
        (PathBuf::from("/sbin/ifconfig"), &[], ifconfig_addresses)
    };
    let shown = program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let listed = tokio::process::Command::new(&program).args(args).stdin(Stdio::null()).output().await;
    match listed {
        Ok(out) if out.status.success() => apply_host_block(limactl, lima_home, name, &parse(&String::from_utf8_lossy(&out.stdout))).await,
        Ok(out) => host_status(Err(format!("{shown} failed: {}", String::from_utf8_lossy(&out.stderr).trim()))),
        Err(error) => host_status(Err(format!("{shown}: {error}"))),
    }
}

/// Re-apply the host block on the running VM `name`. The engine's ready path calls this
/// every time the VM becomes ready: the PC's addresses change with its networks. Only
/// looks: with no Lima it answers not blocked and downloads nothing.
pub async fn block_host(name: &str) -> Value {
    block_host_in(&paths::tools_root(), &lima_home(), name).await
}

async fn block_host_in(tools_root: &Path, lima_home: &Path, name: &str) -> Value {
    let limactl = limactl_in(tools_root);
    if !tokio::fs::metadata(&limactl).await.is_ok_and(|meta| meta.is_file()) {
        return host_status(Err(NOT_SET_UP.into()));
    }
    block_host_with(&limactl, lima_home, name).await
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)] // macOS paths: on Windows `/Users/runner` has no drive, so it is not absolute
    fn the_lima_home_is_the_accounts_whatever_home_a_process_was_given() {
        let (account, child) = (Some(PathBuf::from("/Users/runner")), Some(PathBuf::from("/private/tmp/walls-1/home")));
        // A live case's child (its own HOME) and the set-up (the real one) find one Lima home.
        assert_eq!(lima_home_in(&home_for_lima(account.clone(), child)), PathBuf::from("/Users/runner/.ducky-lima"));
        assert_eq!(lima_home_in(&home_for_lima(account, Some(PathBuf::from("/Users/runner")))), PathBuf::from("/Users/runner/.ducky-lima"));
        // No database entry: HOME, then /tmp; a relative value is never used.
        assert_eq!(home_for_lima(None, Some(PathBuf::from("/h"))), PathBuf::from("/h"));
        assert_eq!(home_for_lima(Some(PathBuf::from("rel")), Some(PathBuf::from("rel2"))), PathBuf::from("/tmp"));
        if cfg!(unix) {
            assert!(account_home().is_some_and(|home| home.is_absolute()), "this account is in the user database");
        }
    }

    #[test]
    fn every_lima_home_comes_from_lima_home() {
        // A copy that reads HOME itself sends one process to another Lima home (CI round 5:
        // the live cases' children made a new machine beside the one set up).
        for (name, source) in [
            ("engine.rs", super::super::engine::SOURCE),
            ("cluster.rs", super::super::cluster::SOURCE),
            ("cli.rs", include_str!("../../cli.rs")),
        ] {
            let product = source.split("\nmod tests {").next().unwrap();
            assert!(product.contains("macos::lima_home()"), "{name} asks lima_home");
            assert!(!product.contains(&[".join(\".ducky", "-lima\")"].concat()), "{name} builds its own Lima home");
        }
    }

    #[test]
    fn each_lima_row_has_a_url_and_a_sha256_per_os_and_arch() {
        for (os, arch, file) in [
            (Os::Macos, Arch::Arm64, "Darwin-arm64"),
            (Os::Macos, Arch::X64, "Darwin-x86_64"),
            (Os::Linux, Arch::Arm64, "Linux-aarch64"),
            (Os::Linux, Arch::X64, "Linux-x86_64"),
        ] {
            let rows: Vec<&Manifest> = MANIFESTS.iter().filter(|spec| spec.os == os && spec.arch == arch).collect();
            assert_eq!(rows.len(), 1, "{os:?} {arch:?}");
            let spec = rows[0];
            assert_eq!((spec.name, spec.kind), ("lima", Kind::Tar));
            assert!(spec.url.starts_with("https://github.com/lima-vm/lima/releases/download/"));
            assert!(spec.url.ends_with(&format!("lima-{LIMA_VERSION}-{file}.tar.gz")), "{}", spec.url);
            assert!(spec.sha256.len() == 64 && spec.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_eq!(spec.folder, format!("lima-{LIMA_VERSION}"), "one folder: limactl_in finds every build");
            let tools = std::env::temp_dir();
            assert!(runtimes::select_in(&MANIFESTS, "lima", Some(runtimes::Target { os, arch }), &tools).is_ok());
        }
        // No Windows build: Windows runs Podman's own WSL machine.
        assert!(MANIFESTS.iter().all(|spec| spec.os != Os::Windows));
    }

    #[test]
    fn lima_yaml_is_vz_and_mounts_only_the_sandboxes_folder() {
        let text = render_as(VZ, Path::new("/Users/a b/Library/Application Support/UEFN-Ducky/sandboxes"), None, &MachineOptions::default());
        assert!(text.contains("\nvmType: vz\n") && text.contains("\ncpus: 2\n") && text.contains("\nmemory: 2GiB\n") && text.contains("\ndisk: 20GiB\n"));
        assert!(!text.contains('@'), "an unfilled value: {text}");
        let mounts: Vec<&str> = text.lines().filter(|line| line.trim_start().starts_with("- location:")).collect();
        assert_eq!(mounts, ["- location: \"/Users/a b/Library/Application Support/UEFN-Ducky/sandboxes\""]);
        assert!(text.contains("  writable: true\n"));
        // No home mount: neither "~" nor the default-mounts base Lima adds it through.
        assert!(!text.contains("location: \"~\"") && !text.contains("_default/mounts"));
        assert!(text.contains("dnf -y install --best podman"));
        assert!(text.contains(r#"unqualified-search-registries = ["docker.io"]"#));
        assert!(text.contains("  hostLoopback: false\n"));
        // The test-only CPU override only ever shrinks the VM.
        assert!(render(Path::new("/s"), Some("1"), &MachineOptions::default()).contains("\ncpus: 1\n"));
        for bad in ["0", "64", "two"] {
            assert!(render(Path::new("/s"), Some(bad), &MachineOptions::default()).contains("\ncpus: 2\n"), "{bad}");
        }
    }

    #[test]
    fn a_chosen_disk_size_goes_into_the_template() {
        let default = render_as(QEMU, Path::new("/s"), None, &MachineOptions::default());
        let chosen = render_as(QEMU, Path::new("/s"), None, &MachineOptions { disk_gb: 60, ..Default::default() });
        assert!(chosen.contains("\ndisk: 60GiB\n"), "{chosen}");
        assert_eq!(chosen.replace("disk: 60GiB", "disk: 20GiB"), default, "nothing else changes");
    }

    #[test]
    fn linux_gets_a_qemu_vm_with_the_same_one_mount() {
        assert_eq!(vm_type(), if cfg!(target_os = "linux") { QEMU } else { VZ });
        let text = render_as(QEMU, Path::new("/home/a b/.local/share/UEFN-Ducky/sandboxes"), None, &MachineOptions::default());
        assert!(text.contains("\nvmType: qemu\n") && !text.contains("vmType: vz") && !text.contains('@'), "{text}");
        let mounts: Vec<&str> = text.lines().filter(|line| line.trim_start().starts_with("- location:")).collect();
        assert_eq!(mounts, ["- location: \"/home/a b/.local/share/UEFN-Ducky/sandboxes\""]);
        // Lima refuses `hostLoopback` on QEMU: the block is the vz guest's only.
        assert!(!text.contains("networkOpts:") && !text.contains("hostLoopback: false"), "{text}");
        // The rest of the template is shared: one file for both.
        let vz = render_as(VZ, Path::new("/s"), None, &MachineOptions::default());
        assert!(vz.contains(HOST_LOOPBACK));
        let as_vz = render_as(QEMU, Path::new("/s"), None, &MachineOptions::default()).replace("vmType: qemu", "vmType: vz").replace("[ \"qemu\" = vz ]", "[ \"vz\" = vz ]").replace("[ \"qemu\" = qemu ]", "[ \"vz\" = qemu ]");
        assert_eq!(as_vz, vz.replace(HOST_LOOPBACK, ""));
    }

    #[test]
    fn lima_yaml_forwards_ports_to_loopback_only() {
        let text = render_as(VZ, Path::new("/s"), None, &MachineOptions::default());
        let hosts: Vec<&str> = text.lines().map(str::trim).filter(|line| line.starts_with("hostIP:")).collect();
        assert_eq!(hosts, ["hostIP: 127.0.0.1"]);
        assert!(text.contains("hostSocket: \"{{.Dir}}/sock/podman.sock\""));
    }

    #[test]
    fn lima_yaml_rejects_the_host_gateway() {
        let text = render_as(VZ, Path::new("/s"), None, &MachineOptions::default());
        // Containers too (FORWARD), and on every boot: Lima reruns system provision scripts.
        assert!(text.contains("iptables -I $chain 1 -d 192.168.5.2 -j REJECT"));
        assert!(!text.contains("192.168.5.3 -j"), "DNS must stay open");
        // vz's DNS is the gateway's port 53: let through, and inserted after the REJECT so it
        // sits above it (an `-I 1` goes first).
        let accept = "iptables -I $chain 1 -d 192.168.5.2 -p $proto --dport 53 -j ACCEPT";
        let reject = "iptables -I $chain 1 -d 192.168.5.2 -j REJECT";
        assert!(text.find(accept).is_some_and(|at| at > text.find(reject).unwrap()), "{text}");
        assert!(text.contains("for chain in OUTPUT FORWARD; do") && text.contains("for proto in udp tcp; do"));
        assert!(text.contains("  hostLoopback: false\n"));
        // The port-53 hole is vz's; replies to Lima's SSH and its rewritten DNS are QEMU's.
        assert!(text.contains("if [ \"vz\" = vz ]; then") && text.contains("if [ \"vz\" = qemu ]; then"));
        let qemu = render_as(QEMU, Path::new("/s"), None, &MachineOptions::default());
        assert!(qemu.contains("if [ \"qemu\" = vz ]; then") && qemu.contains("--ctorigdst 192.168.5.3 --ctorigdstport 53 -j ACCEPT"));
    }

    #[test]
    fn a_qemu_guest_closes_the_gateway_whole_and_every_rule_is_read_back() {
        let script = host_block_rules_for(QEMU, &ips(&["192.168.1.20", "2001:db8::20"]));
        assert!(!script.contains("--dport 53"), "no port hole on QEMU: {script}");
        let dns = "iptables -A DUCKY-HOST -d 192.168.5.2 -m conntrack --ctorigdst 192.168.5.3 --ctorigdstport 53 -j RETURN";
        assert!(script.find(dns).is_some_and(|at| at < script.find("iptables -A DUCKY-HOST -d 192.168.5.2 -j REJECT").unwrap()), "Lima's rewritten DNS passes: {script}");
        // Replies to the host's own SSH pass, above the gateway's REJECT; vz has no such line.
        let replies = "iptables -A DUCKY-HOST -d 192.168.5.2 -m conntrack --ctstate ESTABLISHED,RELATED -j RETURN";
        assert!(script.find(replies).is_some_and(|at| at < script.find("iptables -A DUCKY-HOST -d 192.168.5.2 -j REJECT").unwrap()), "{script}");
        assert!(!host_block_rules(&[]).contains("conntrack"));
        assert!(render_as(QEMU, Path::new("/s"), None, &MachineOptions::default()).contains("if [ \"qemu\" = qemu ]; then"));
        for rule in ["iptables -A DUCKY-HOST -d 192.168.5.2 -j REJECT", "iptables -A DUCKY-HOST -d 192.168.1.20 -j REJECT", "ip6tables -A DUCKY-HOST -d 2001:db8::20 -j REJECT"] {
            assert!(script.contains(rule), "{rule}\n{script}");
            // Each rule is checked after every add: a missing one fails the script (set -e).
            let check = rule.replace(" -A ", " -C ");
            assert!(script.find(&check).is_some_and(|at| at > script.rfind(" -A DUCKY-HOST ").unwrap()), "{check}\n{script}");
        }
        for table in ["iptables", "ip6tables"] {
            for chain in ["OUTPUT", "FORWARD"] {
                assert!(script.contains(&format!("\n{table} -C {chain} -j DUCKY-HOST\n")), "{table} {chain}");
            }
        }
        assert!(script.starts_with("set -e\n"));
        // The Mac's script keeps its DNS hole and gets the same read-back.
        let vz = host_block_rules(&ips(&["192.168.1.20"]));
        assert!(vz.contains("--dport 53 -j RETURN") && vz.contains("iptables -C DUCKY-HOST -d 192.168.1.20 -j REJECT"));
    }

    #[test]
    fn the_guest_always_has_iptables_before_any_rule() {
        let text = render(Path::new("/s"), None, &MachineOptions::default());
        // Provisioning retries its installs (Lima reports the VM up even when they failed) and
        // the readiness probe waits for both programs, so a VM without them never starts.
        assert!(text.contains("for try in 1 2 3; do") && text.contains("dnf -y install --best iptables-nft") && text.contains("[ \"$try\" = 3 ] && exit 1"));
        let probe = text.lines().find(|line| line.contains("timeout 300s")).unwrap();
        assert!(probe.contains("[ -x /usr/sbin/iptables ]") && probe.contains("[ -x /usr/sbin/ip6tables ]") && probe.contains("command -v podman"), "{probe}");
        // The host block installs it itself before its first rule, and fails when it can't.
        let script = host_block_rules(&ips(&["192.168.1.20"]));
        let lines: Vec<&str> = script.lines().collect();
        assert_eq!(lines[..2], ["set -e", INSTALL_IPTABLES]);
        assert!(!INSTALL_IPTABLES.contains("|| true"));
    }

    #[test]
    #[cfg(unix)] // a real shell
    fn a_program_that_ignores_the_stop_holds_the_machine_for_seconds_only() {
        for vm in [VZ, QEMU] {
            assert!(host_block_rules_for(vm, &[]).contains(STOP_LIMIT), "every start, so a machine made earlier gets it too");
        }
        let dir = std::env::temp_dir().join(format!("ducky-stop-limit-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = |name: &str| dir.join(name).display().to_string();
        let run = |systemctl: &str| {
            let script = STOP_LIMIT.replace("/etc/systemd", &at("systemd"));
            let script = format!("set -e\nsystemctl() {{ echo \"$@\" >> {}; {systemctl}; }}\n{script}\necho went on\n", at("asked"));
            let out = std::process::Command::new("sh").args(["-c", &script]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), "went on\n", "{}", String::from_utf8_lossy(&out.stderr));
        };
        run("false"); // a systemd that can't reload: the next start of the machine reads it
        run("true");
        assert_eq!(std::fs::read_to_string(dir.join("systemd/user.conf.d/50-ducky.conf")).unwrap(), "[Manager]\nDefaultTimeoutStopSec=15s\n");
        assert_eq!(std::fs::read_to_string(dir.join("asked")).unwrap(), "reload user@*.service\n", "asked once, not on every start");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_guests_containers_get_the_home_block_too() {
        for vm in [VZ, QEMU] {
            let script = host_block_rules_for(vm, &[]);
            assert!(script.contains(INSTALL_NFT) && script.contains(super::super::windows::LAN_MODULES_SCRIPT), "{script}");
            // A container that names no network passes the rules too.
            assert!(script.contains(&super::super::windows::bridge_default_script()), "{script}");
        }
        let me = include_str!("macos.rs").replace("\r\n", "\n");
        let apply = &me[me.find("pub async fn apply_host_block").unwrap()..];
        let apply = &apply[..apply.find("\n}\n").unwrap()];
        // After the PC's own addresses, as the user, on every apply; never in the cluster's VM.
        assert!(apply.find("host_status(applied").unwrap() < apply.find("windows::lan_script()").unwrap());
        assert!(apply.contains("name, false, &super::windows::lan_script()") && apply.contains("cluster::LIMA_INSTANCE"));
    }

    #[test]
    fn two_applies_at_once_take_turns_in_the_guest() {
        for vm in [VZ, QEMU] {
            let script = host_block_rules_for(vm, &ips(&["192.168.1.20", "2001:db8::20"]));
            let lines: Vec<&str> = script.lines().collect();
            // The lock is taken before the first flush and held to the last read-back.
            let lock = lines.iter().position(|l| *l == ONE_APPLY).expect("the apply lock");
            let flush = lines.iter().position(|l| l.contains(&format!("-F {HOST_CHAIN}"))).unwrap();
            assert!(lock < flush, "{script}");
            assert!(ONE_APPLY.contains("flock -w 120 9") && !ONE_APPLY.contains("|| true"), "a lock that times out fails the apply");
        }
    }

    #[test]
    fn only_a_silent_guest_or_a_cut_off_download_is_tried_again() {
        let vsock = "limactl start failed: 9 to proxy for the vsock port\"\ntime=\"2026-12-19T13:09:40Z\" level=fatal msg=\"did not receive an event with the `running` status\"";
        assert!(transient_start(vsock));
        let cut_off = "limactl start failed: Downloading the image (Fedora.qcow2)\ntime=\"2026-12-22T04:51:32Z\" level=fatal msg=\"failed to download `https://download.fedoraproject.org/Fedora.qcow2`: unexpected EOF\"";
        assert!(transient_start(cut_off));
        assert!(!transient_start("level=info msg=\"( 1/6) SSH connection (essential)\"\nlevel=fatal msg=\"field `vmType` must be one of qemu, vz\""), "Lima's progress lines are no reason");
        for setting in ["limactl start failed: field `vmType` must be one of qemu, vz", "limactl: No such file or directory", "limactl start took longer than 1800 s"] {
            assert!(!transient_start(setting), "{setting}");
        }
        let me = include_str!("macos.rs").replace("\r\n", "\n");
        let set_up = &me[me.find("pub async fn setup_lima").unwrap()..];
        let set_up = &set_up[..set_up.find("\n}\n").unwrap()];
        let (retry, stop) = (set_up.find("transient_start(error)").unwrap(), set_up.find("stop_force(").unwrap());
        assert!(retry < stop && set_up.matches("start_once(").count() == 2, "one retry, after a forced stop");
    }

    /// A stand-in `limactl`: `start` always gives up as Lima does after its ten minutes, `shell`
    /// answers with the next word in the file `answers` (`silent` fails), and keeps to the last.
    #[cfg(unix)]
    fn gives_up_watching(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let (fake, at) = (dir.join("limactl"), |name: &str| dir.join(name).display().to_string());
        std::fs::write(dir.join("answers"), "try\n").unwrap();
        let text = format!(
            "#!/bin/sh\necho \"$1\" >> '{log}'\nif [ \"$1\" = start ]; then echo 'level=fatal msg=\"{NOT_RUNNING_YET}\"' >&2; exit 1; fi\ncat > /dev/null\nword=$(sed -n 1p '{answers}')\n[ \"$(wc -l < '{answers}')\" -gt 1 ] && sed 1d '{answers}' > '{answers}.new' && mv '{answers}.new' '{answers}'\n[ \"$word\" = silent ] && exit 255\necho \"$word\"\n",
            log = at("log"),
            answers = at("answers"),
        );
        std::fs::write(&fake, text).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Another test's fork can hold the new file open for a moment: "Text file busy".
        let runs = || std::process::Command::new(&fake).arg("try").stdin(Stdio::null()).output().is_ok();
        assert!((0..100).any(|_| runs() || { std::thread::sleep(Duration::from_millis(20)); false }));
        fake
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_guest_still_installing_after_limas_ten_minutes_is_waited_for() {
        let dir = std::env::temp_dir().join(format!("ducky-lima-wait-{}-{}", std::process::id(), crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let limactl = gives_up_watching(&dir);
        let answers = |guest: &[&str]| {
            let _ = std::fs::remove_file(dir.join("log"));
            std::fs::write(dir.join("answers"), guest.join("\n") + "\n").unwrap();
        };
        let looks = || std::fs::read_to_string(dir.join("log")).unwrap_or_default().lines().filter(|l| *l == "shell").count();
        let (minute, soon) = (Duration::from_secs(60), Duration::from_millis(1));
        for (guest, ends, looked) in [
            (&["busy", "silent", "silent", "busy", "ready"][..], true, 5),
            // Silent: a new start is the help, so it hears that at once.
            (&["silent"][..], false, 3),
            // Its installation ended without Podman.
            (&["busy", "broken"][..], false, 2),
        ] {
            answers(guest);
            assert_eq!((finishes_within(&limactl, &dir, "ducky-1", minute, soon).await, looks()), (ends, looked), "{guest:?}");
        }
        // Never longer than its limit.
        answers(&["busy"]);
        assert!(!finishes_within(&limactl, &dir, "ducky-1", Duration::ZERO, soon).await);
        // The start itself: Lima's failure is none when the guest gets there.
        answers(&["ready"]);
        assert_eq!(start_once(&limactl, &dir, "ducky-1", &dir.join("ducky-1.yaml"), false).await, Ok(()));
        answers(&["broken"]);
        let error = start_once(&limactl, &dir, "ducky-1", &dir.join("ducky-1.yaml"), false).await.unwrap_err();
        assert!(transient_start(&error), "it is started once more: {error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn ips(list: &[&str]) -> Vec<std::net::IpAddr> {
        list.iter().map(|ip| ip.parse().unwrap()).collect()
    }

    #[test]
    fn the_macs_own_addresses_are_rejected() {
        let ifconfig = "en0: flags=8863<UP>\n\tinet6 fe80::1c2:3%en0 prefixlen 64\n\tinet 192.168.1.20 netmask 0xffffff00 broadcast 192.168.1.255\n\tinet6 2001:db8::20 prefixlen 64\n";
        let found = ifconfig_addresses(ifconfig);
        assert_eq!(found, ips(&["fe80::1c2:3", "192.168.1.20", "2001:db8::20"]));
        let script = host_block_rules(&found);
        for rule in ["iptables -A DUCKY-HOST -d 192.168.5.2 -j REJECT", "iptables -A DUCKY-HOST -d 192.168.1.20 -j REJECT", "ip6tables -A DUCKY-HOST -d 2001:db8::20 -j REJECT", "ip6tables -A DUCKY-HOST -d fe80::1c2:3 -j REJECT"] {
            assert!(script.contains(rule), "{rule}\n{script}");
        }
        for table in ["iptables", "ip6tables"] {
            for chain in ["OUTPUT", "FORWARD"] {
                assert!(script.contains(&format!("{table} -I {chain} 1 -j DUCKY-HOST")), "{table} {chain}");
            }
        }
    }

    #[test]
    fn the_chain_is_replaced_not_appended() {
        let before = host_block_rules(&ips(&["192.168.1.20"]));
        let after = host_block_rules(&ips(&["10.0.0.7"]));
        assert!(!after.contains("192.168.1.20") && after.contains("-d 10.0.0.7 -j REJECT"));
        for script in [&before, &after] {
            let lines: Vec<&str> = script.lines().collect();
            let flush = lines.iter().position(|line| *line == "iptables -F DUCKY-HOST").unwrap();
            let first_add = lines.iter().position(|line| line.contains(" -A DUCKY-HOST ")).unwrap();
            assert!(flush < first_add);
            // The hooks into OUTPUT and FORWARD are checked first, so a second apply adds none.
            assert!(lines.iter().filter(|line| line.contains("-I OUTPUT")).all(|line| line.starts_with("iptables -C OUTPUT") || line.starts_with("ip6tables -C OUTPUT")));
            assert!(!script.contains("-A OUTPUT") && !script.contains("-A FORWARD"));
        }
    }

    #[test]
    fn loopback_and_dns_stay_out_of_the_list() {
        let script = host_block_rules(&ips(&["127.0.0.1", "::1", "0.0.0.0", "192.168.5.3", "224.0.0.251", "192.168.1.20", "192.168.1.20"]));
        let rejected: Vec<&str> = script.lines().filter(|line| line.contains(" -A DUCKY-HOST ")).collect();
        assert_eq!(
            rejected,
            [
                "iptables -A DUCKY-HOST -d 192.168.5.2 -p udp --dport 53 -j RETURN",
                "iptables -A DUCKY-HOST -d 192.168.5.2 -p tcp --dport 53 -j RETURN",
                "iptables -A DUCKY-HOST -d 192.168.5.2 -j REJECT",
                "iptables -A DUCKY-HOST -d 192.168.1.20 -j REJECT"
            ]
        );
    }

    fn tools() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-lima-tools-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn set_up_downloads_lima_once_and_the_looking_calls_never_do() {
        let dir = tools();
        let limactl = limactl_in(&dir);
        assert_eq!(limactl, dir.join(format!("lima-{LIMA_VERSION}")).join("bin").join("limactl"), "where the pinned download unpacks");
        // Looking: no Lima is "not set up", and nothing appears in the tools folder.
        let looked = block_host_in(&dir, &dir.join("home"), "ducky-0123456789ab").await;
        assert_eq!(looked["host_blocked"], false);
        assert!(looked["host_block"].as_str().unwrap().contains(NOT_SET_UP), "{looked}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "a looking call downloaded something");
        // Set-up on an empty tools folder: the download runs first, then limactl is there to start.
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let fetch = || async {
            asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::fs::create_dir_all(limactl.parent().unwrap()).unwrap();
            std::fs::write(&limactl, "lima").unwrap();
            json!({"ok": true})
        };
        assert_eq!(lima_in(&dir, fetch).await, Ok(limactl.clone()));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Already there: never downloaded twice.
        assert_eq!(lima_in(&dir, || async { panic!("downloaded twice") }).await, Ok(limactl.clone()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refused_lima_download_names_the_host_and_the_status() {
        let dir = tools();
        let refused = lima_in(&dir, || async { json!({"ok": false, "error": "Setting up lima failed: http 403"}) }).await;
        assert_eq!(refused, Err(format!("Lima {LIMA_VERSION} could not be downloaded from github.com: http 403")));
        assert!(!limactl_in(&dir).exists());
        // An install that says ok without the program is not a set-up.
        let empty = lima_in(&dir, || async { json!({"ok": true}) }).await.unwrap_err();
        assert!(empty.contains("is not there"), "{empty}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_up_is_the_only_caller_that_downloads_lima() {
        let me = include_str!("macos.rs").replace("\r\n", "\n");
        let product = &me[..me.find("\nmod tests {").unwrap()];
        assert_eq!(product.matches("runtimes::setup").count(), 1, "one download call in this file");
        let set_up = &product[product.find("pub async fn setup_lima").unwrap()..];
        assert!(set_up[..set_up.find("\n}\n").unwrap()].contains("runtimes::setup_pinned(\"lima\")"));
        // The other limactl starters take the path from here and download nothing.
        for (file, text) in [("engine.rs", super::super::engine::SOURCE), ("cluster.rs", super::super::cluster::SOURCE), ("uninstall.rs", include_str!("uninstall.rs")), ("compose.rs", include_str!("compose.rs"))] {
            assert!(!text.contains("setup(\"lima\")") && !text.contains("setup_pinned(\"lima\")"), "{file} downloads Lima");
        }
    }

    #[tokio::test]
    async fn a_failed_apply_reports_host_blocked_false() {
        let missing = std::env::temp_dir().join(format!("ducky-no-limactl-{}", crate::api::uuid4())).join("limactl");
        let answer = apply_host_block(&missing, Path::new("/tmp/lima"), INSTANCE, &ips(&["192.168.1.20"])).await;
        assert_eq!(answer["host_blocked"], false);
        assert!(answer["host_block"].as_str().unwrap().contains("not blocked"), "{answer}");
        assert_eq!(host_status(Ok(1))["host_blocked"], true);
    }

    #[test]
    fn the_lima_home_is_short_enough_for_its_sockets() {
        // A 32-character macOS account name (the longest a short name gets).
        let home = lima_home_in(Path::new(&format!("/Users/{}", "u".repeat(32))));
        assert!(socket_fits(&home, INSTANCE), "{}", longest_socket(&home, INSTANCE).display());
        // The engine's own machine name (`engine::machine_name`: `ducky-` and 12 hex digits).
        assert!(socket_fits(&home, "ducky-0123456789ab"), "{}", longest_socket(&home, "ducky-0123456789ab").display());
        assert!(!home.to_string_lossy().contains("Application Support"));
        let support = Path::new("/Users/someone/Library/Application Support/UEFN-Ducky/vm/lima-home-folder");
        assert!(!socket_fits(support, "a-much-longer-instance-name"));
    }

    fn tar_gz(dir: &Path, folder: &str, out: &str) {
        #[cfg(windows)]
        let tar = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("System32").join("tar.exe");
        #[cfg(not(windows))]
        let tar = PathBuf::from("tar");
        let made = std::process::Command::new(tar).current_dir(dir).args(["-czf", out, folder]).status().unwrap();
        assert!(made.success());
    }

    #[test]
    fn a_tarball_unpacks_through_a_part_folder() {
        let dir = std::env::temp_dir().join(format!("ducky-lima-{}", crate::api::uuid4()));
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("bin").join("limactl"), "lima").unwrap();
        std::fs::create_dir_all(src.join("share")).unwrap();
        tar_gz(&src, ".", "../lima.tar.gz");
        std::fs::create_dir_all(src.join("empty")).unwrap();
        tar_gz(&src.join("empty"), ".", "../../broken.tar.gz");
        let dest = dir.join("tools").join(MANIFESTS[0].folder);
        // A leftover half-unpacked folder from an earlier try is replaced, never used.
        let part = dir.join("tools").join(format!("{}.part", MANIFESTS[0].folder));
        std::fs::create_dir_all(part.join("bin")).unwrap();
        std::fs::write(part.join("bin").join("limactl"), "stale").unwrap();
        let spec = &MANIFESTS[0];
        runtimes::install(&dir.join("lima.tar.gz"), &dest, spec.kind, spec.strip, spec.check).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join(spec.check)).unwrap(), "lima");
        assert!(!part.exists());
        // A tarball without limactl never replaces the ready folder.
        assert!(runtimes::install(&dir.join("broken.tar.gz"), &dest, spec.kind, spec.strip, spec.check).is_err());
        assert_eq!(std::fs::read_to_string(dest.join(spec.check)).unwrap(), "lima");
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
