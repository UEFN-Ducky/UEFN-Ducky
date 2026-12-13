//! The real cluster's own machine (S7.9). kind runs privileged node containers, so it never
//! shares a machine with the PC's drives: Windows gets a second, rootful Podman machine
//! `<name>-k8s` with WSL automount and interop off; macOS a second Lima VM with no mounts;
//! Linux the person's rootless Podman with nothing of the PC mounted (kind nodes get no
//! extraMounts). Made on first cluster use, checked after every start (a WSL update could
//! turn automount back on), stopped after 10 idle minutes and with Ducky's shutdown.
//! Images reach it only through `kind load image-archive` (S7.10).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::super::runtimes::{self, Arch, Os, Target};
use super::super::wsl;
use super::kind;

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
const SHOWN: &str = "ducky-drives-shown";
const HIDDEN: &str = "ducky-drives-hidden";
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

/// `limactl start` for the macOS cluster VM: Lima's Podman template with every mount removed.
pub fn lima_create_args(instance: &str) -> Vec<String> {
    vec![
        "start".into(),
        "--tty=false".into(),
        format!("--name={instance}"),
        "--vm-type=vz".into(),
        format!("--cpus={CPUS}"),
        format!("--memory={}", MEMORY_MB / 1024),
        format!("--disk={DISK_GB}"),
        "--mount-none".into(),
        "template:podman".into(),
    ]
}

/// Prints [`SHOWN`] when any of the PC is visible in the machine: a drive under `/mnt`, a
/// non-empty `/mnt/c` or `/Users`, or a host share (drvfs, 9p, virtiofs, sshfs) mounted.
pub fn drive_check_script() -> String {
    format!(
        "if grep -qE '^[^ ]+ /mnt/[a-z] ' /proc/mounts || grep -qE ' (drvfs|9p|virtiofs|fuse\\.sshfs) ' /proc/mounts \
         || [ -n \"$(ls -A /mnt/c 2>/dev/null)\" ] || [ -n \"$(ls -A /Users 2>/dev/null)\" ]; then echo {SHOWN}; else echo {HIDDEN}; fi"
    )
}

/// The check passed only when it printed the hidden token (a failed check is not a pass).
pub fn drives_hidden(check: &Result<String, String>) -> bool {
    check.as_ref().is_ok_and(|said| said.contains(HIDDEN) && !said.contains(SHOWN))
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
}

#[derive(Debug)]
struct Idle {
    up: bool,
    clusters: u32,
    since: Instant,
}

/// One cluster machine: setup one at a time, idle tracking for the 10-minute stop.
pub struct ClusterMachine<H: Host> {
    pub host: H,
    busy: tokio::sync::Mutex<()>,
    idle: Mutex<Idle>,
}

impl<H: Host> ClusterMachine<H> {
    pub fn new(host: H) -> Self {
        Self { host, busy: tokio::sync::Mutex::new(()), idle: Mutex::new(Idle { up: false, clusters: 0, since: Instant::now() }) }
    }

    fn mark(&self, up: bool) {
        let mut idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
        idle.up = up;
        idle.since = Instant::now();
        if !up {
            idle.clusters = 0;
        }
    }

    /// S7.10 calls this when a cluster comes up on the machine.
    pub fn cluster_started(&self) {
        let mut idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
        idle.clusters += 1;
        idle.since = Instant::now();
    }

    /// S7.10 calls this when a cluster is deleted; the idle clock starts again.
    pub fn cluster_stopped(&self) {
        let mut idle = self.idle.lock().unwrap_or_else(|poison| poison.into_inner());
        idle.clusters = idle.clusters.saturating_sub(1);
        idle.since = Instant::now();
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
        let already = self.host.exists().await;
        let up = if already { self.host.start().await } else { self.host.create().await };
        if let Err(error) = up {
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
        json!({
            "ok": true, "machine": name, "drives_hidden": true, "already": already,
            "kind": tools.kind.to_string_lossy(), "kubectl": tools.kubectl.to_string_lossy(), "helm": tools.helm.to_string_lossy(),
        })
    }

    /// Stop the machine (idle, or Ducky's shutdown); waits for a setup in progress.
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
}

// ---- the real machines ----

/// Runs a program with its environment; Ok(stdout), else Err(the tail of what it said).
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
            let said = said.trim();
            Err(format!("{shown}: {}", said.chars().skip(said.chars().count().saturating_sub(600)).collect::<String>()))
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
    Lima { limactl: PathBuf, home: PathBuf },
    Linux,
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
        match self.driver()? {
            Driver::Podman { exe, env } if args.first().map(String::as_str) == Some("machine") => run(&exe, &args, &env, seconds).await,
            Driver::Podman { exe, env } => run(&exe, &args, &container_env(&env, &self.name()), seconds).await,
            _ => Err("not a Podman machine".into()),
        }
    }

    async fn limactl(&self, args: Vec<String>, seconds: u64) -> Result<String, String> {
        match self.driver()? {
            Driver::Lima { limactl, home } => run(&limactl, &args, &[("LIMA_HOME".into(), home.to_string_lossy().into_owned())], seconds).await,
            _ => Err("not a Lima VM".into()),
        }
    }

    fn machine(&self, verb: &str) -> Vec<String> {
        vec!["machine".into(), verb.into(), self.name()]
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
            Some(Os::Macos) => {
                let lima = runtimes::setup("lima").await;
                if lima["ok"] != true {
                    return Err(unavailable(&format!("Lima could not be set up ({})", lima["error"].as_str().unwrap_or("unknown error"))));
                }
                *self.name.lock().unwrap_or_else(|poison| poison.into_inner()) = LIMA_INSTANCE.into();
                let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp")).join(".ducky-lima");
                Driver::Lima { limactl: Path::new(lima["path"].as_str().unwrap_or_default()).join("bin").join("limactl"), home }
            }
            Some(Os::Linux) => {
                tokio::task::spawn_blocking(super::rootless::linux_cluster_ready).await.map_err(|error| error.to_string())??;
                *self.name.lock().unwrap_or_else(|poison| poison.into_inner()) = "rootless podman".into();
                Driver::Linux
            }
            None => return Err(unavailable("this PC's OS or CPU has no cluster tools")),
        };
        *self.driver.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(driver);
        Ok(())
    }

    async fn tools(&self) -> Result<kind::Tools, String> {
        kind::ensure_tools().await
    }

    fn name(&self) -> String {
        self.name.lock().unwrap_or_else(|poison| poison.into_inner()).clone()
    }

    async fn exists(&self) -> bool {
        match self.driver() {
            Ok(Driver::Podman { .. }) => self.podman(self.machine("inspect"), 60).await.is_ok(),
            Ok(Driver::Lima { home, .. }) => tokio::fs::metadata(home.join(LIMA_INSTANCE).join("lima.yaml")).await.is_ok_and(|meta| meta.is_file()),
            Ok(Driver::Linux) => true,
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
            Driver::Lima { .. } => self.limactl(lima_create_args(LIMA_INSTANCE), INIT_SECONDS * 2).await.map(|_| ()),
            Driver::Linux => Ok(()),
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
            Driver::Lima { .. } => self.limactl(vec!["start".into(), "--tty=false".into(), LIMA_INSTANCE.into()], INIT_SECONDS).await.map(|_| ()),
            Driver::Linux => Ok(()),
        }
    }

    async fn stop(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => self.podman(self.machine("stop"), 180).await.map(|_| ()),
            Driver::Lima { .. } => self.limactl(vec!["stop".into(), LIMA_INSTANCE.into()], 180).await.map(|_| ()),
            Driver::Linux => Ok(()),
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
            Driver::Linux => Ok(()),
        }
    }

    async fn bridge_check(&self) -> Result<(), String> {
        match self.driver()? {
            Driver::Podman { .. } => match self.shell(true, BRIDGE_CHECK).await {
                Ok(said) if said.contains("ducky-bridge-ok") => Ok(()),
                Ok(said) => Err(said.trim().chars().take(300).collect()),
                Err(error) => Err(error),
            },
            _ => Ok(()),
        }
    }

    async fn shell(&self, root: bool, script: &str) -> Result<String, String> {
        let mut inner: Vec<String> = Vec::new();
        if root {
            inner.push("sudo".into());
        }
        inner.extend(["sh".into(), "-c".into(), script.into()]);
        match self.driver()? {
            Driver::Podman { .. } => {
                let mut args = self.machine("ssh");
                args.extend(inner);
                self.podman(args, 120).await
            }
            Driver::Lima { .. } => {
                let mut args = vec!["shell".to_string(), LIMA_INSTANCE.into()];
                args.extend(inner);
                self.limactl(args, 120).await
            }
            Driver::Linux => Err("the Linux cluster runs on the PC's own Podman; there is no machine shell".into()),
        }
    }

    fn has_own_machine(&self) -> bool {
        !matches!(self.driver(), Ok(Driver::Linux))
    }
}

/// Ducky's one cluster machine.
pub static MACHINE: LazyLock<ClusterMachine<RealHost>> = LazyLock::new(|| ClusterMachine::new(RealHost::new()));
static WATCHING: AtomicBool = AtomicBool::new(false);

/// S7.9's entry: the cluster machine, set up on first use; starts the idle watch once.
pub async fn ensure_k8s_machine() -> Value {
    let answer = MACHINE.ensure().await;
    if answer["ok"] == true && !WATCHING.swap(true, Ordering::SeqCst) {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                MACHINE.stop_if_idle(Instant::now()).await;
            }
        });
    }
    answer
}

/// Ducky's shutdown: stop the cluster machine if it is up.
pub async fn shutdown() {
    let _ = MACHINE.stop().await;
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
            Ok(())
        }
        async fn stop(&self) -> Result<(), String> {
            self.stops.fetch_add(1, Ordering::SeqCst);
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
        async fn shell(&self, _root: bool, script: &str) -> Result<String, String> {
            assert_eq!(script, drive_check_script());
            Ok(if self.shows_drives { format!("{SHOWN}\n") } else { format!("{HIDDEN}\n") })
        }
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
        assert!(source.contains("run(&exe, &args, &container_env(&env, &self.name()), seconds)"));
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
        assert!(!lima.iter().any(|arg| arg.starts_with("--mount=") || arg.starts_with("--set")));
        assert_ne!(LIMA_INSTANCE, "ducky", "never Ducky's own VM, which mounts the sandboxes folder");
        let data = std::env::temp_dir().join(format!("ducky-k8s-{}", crate::api::uuid4()));
        let name = machine_name(&data);
        assert!(name.starts_with("uefn-ducky-") && name.ends_with("-k8s"), "{name}");
        assert_eq!(machine_name(&data), name, "kept once made");
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn the_drive_check_needs_its_token() {
        let check = drive_check_script();
        assert!(check.contains("/mnt/c") && check.contains("/Users") && check.contains("drvfs|9p|virtiofs"));
        assert!(drives_hidden(&Ok(format!("{HIDDEN}\n"))));
        assert!(!drives_hidden(&Ok(format!("{SHOWN}\n"))));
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
}
