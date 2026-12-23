//! Ducky's Podman machine on Windows (S6.2, S6.2b): one rootless WSL machine kept apart from
//! the person's own Podman (private profile and data folders, S1.3 step 2), named once per
//! install, created with its limits, mounting only the sandboxes folder when that verifies
//! (S1.3 step 6) and with the PC's own addresses rejected inside it (S1.3 step 5).
//! The WSL distro shows as `podman-<name>` in `wsl -l`. The machine is driven only through
//! `podman machine ssh`: running commands in the distro directly dropped Podman's socket.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};

use super::super::{paths, runtimes, wsl};

pub const CPUS: u32 = 2;
pub const MEMORY_MB: u32 = 2048;
pub const DISK_GB: u32 = 20;
/// S1.3: the first `init --now` took 150 s.
const INIT_SECONDS: u64 = 600;
/// Files in [`data_dir`]: this install's machine name / the machine exists / drives hidden.
const NAME: &str = "machine-name";
const READY: &str = "machine-ready";
const MOUNTS: &str = "mounts";
/// [`MOUNTS`] values. `-2`: Ducky's folder is mounted at `/ducky/data` after each start. A
/// machine marked by an earlier Ducky (`one-folder`, `automount`: the mount came from fstab,
/// under `/mnt/c/Users/...`) is set up once more.
const ONE_FOLDER: &str = "one-folder-2";
const AUTOMOUNT_KEPT: &str = "automount-2";
const EXE: &str = "podman-exe";

pub const NEEDS_OPENSSH: &str = "Ducky's Podman machine needs Windows' OpenSSH client (ssh-keygen). Add it in Settings > System > Optional features > OpenSSH Client.";

static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The machine's private home, data and temp; outside the sandboxes folder it mounts.
pub fn data_dir() -> PathBuf {
    crate::app_data_dir().join("vm").join("podman")
}

/// This install's machine name, made once and kept in `data`: the pipe and the WSL distro
/// (`podman-<name>`) are global, so two installs on one PC must not share it.
#[allow(clippy::disallowed_methods)] // a small file, called from spawn_blocking or tests
pub fn machine_name(data: &Path) -> String {
    let file = data.join(NAME);
    if let Some(kept) = kept_name(&file) {
        return kept;
    }
    let id: String = crate::api::uuid4().chars().filter(char::is_ascii_hexdigit).take(8).collect::<String>().to_ascii_lowercase();
    let name = format!("uefn-ducky-{id}");
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(&file, &name);
    name
}

fn valid_name(name: &str) -> bool {
    name.starts_with("uefn-ducky-") && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[allow(clippy::disallowed_methods)] // a small file
fn kept_name(file: &Path) -> Option<String> {
    let kept = std::fs::read_to_string(file).ok()?;
    let kept = kept.trim();
    valid_name(kept).then(|| kept.to_string())
}

/// Before a set-up or start: `data` keeps `name` (the machine this run of Ducky looks for)
/// when it keeps no valid name. A removal by another process (`--remove-sandbox-vm`, an
/// uninstall, the tab's own removal) deletes the whole folder, name too: `ensure_ready` then
/// made a machine under a new name the running engine never looked for, and every look
/// started another set-up (`setting_up … making the machine` until a restart).
// ponytail: a different valid name written by another process while this one runs still
// needs a restart; make the engine's name live if that ever shows.
#[allow(clippy::disallowed_methods)] // a small file, called from the set-up thread or tests
pub fn keep_name(data: &Path, name: &str) {
    let file = data.join(NAME);
    if kept_name(&file).is_some() || !valid_name(name) {
        return;
    }
    let _ = std::fs::create_dir_all(data);
    let _ = std::fs::write(&file, name);
}

/// `machine init` arguments: rootless (never `--rootful`), with the machine's own limits.
pub fn init_args(name: &str) -> Vec<String> {
    let mut args: Vec<String> = ["machine", "init", name, "--now"].map(String::from).into();
    for (flag, value) in [("--cpus", CPUS), ("--memory", MEMORY_MB), ("--disk-size", DISK_GB)] {
        args.push(flag.into());
        args.push(value.to_string());
    }
    args
}

fn system32() -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into()).join("System32")
}

/// What `machine init` needs on PATH that this PC lacks, as its reason.
#[allow(clippy::disallowed_methods)] // two stats
pub fn missing_tool(system: &Path) -> Option<&'static str> {
    if !system.join("wsl.exe").is_file() {
        return wsl::WslState::NotInstalled.reason();
    }
    if !system.join("OpenSSH").join("ssh-keygen.exe").is_file() {
        return Some(NEEDS_OPENSSH);
    }
    None
}

/// Podman's environment: `XDG_CONFIG_HOME` is ignored on Windows, so the whole profile moves;
/// `ssh-keygen` (OpenSSH) and `wsl.exe` (System32) must be on PATH for `machine init`.
pub fn machine_env(data: &Path, podman_bin: &Path) -> Vec<(String, String)> {
    let system = system32();
    let inherited = std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect::<Vec<_>>()).unwrap_or_default();
    let path = std::env::join_paths([podman_bin.to_path_buf(), system.join("OpenSSH"), system].into_iter().chain(inherited))
        .map(|joined| joined.to_string_lossy().into_owned())
        .unwrap_or_default();
    let at = |sub: &str| data.join(sub).to_string_lossy().into_owned();
    vec![
        ("USERPROFILE".into(), at("home")),
        ("HOME".into(), at("home")),
        // podman-connections.json lives in %APPDATA%\containers (S1.13): never the person's.
        ("APPDATA".into(), at("appdata")),
        ("XDG_DATA_HOME".into(), at("data")),
        ("TEMP".into(), at("temp")),
        ("TMP".into(), at("temp")),
        ("PATH".into(), path),
        // PATH keeps the PC's own folders (wsl.exe, OpenSSH): never its compose.
        super::compose::provider(),
    ]
}

/// Has Ducky's machine been created on this PC? Cheap: a marker, no process.
#[allow(clippy::disallowed_methods)] // a stat, called from spawn_blocking or tests
pub fn machine_exists() -> bool {
    data_dir().join(READY).is_file()
}

/// The one-folder check passed only when it printed its token.
pub fn drives_hidden(check: &Result<String, String>) -> bool {
    check.as_ref().is_ok_and(|said| said.contains("ducky-one-folder"))
}

/// The PC's addresses a machine could dial: no loopback, no unspecified.
fn dialable(pc: &[IpAddr]) -> Vec<&IpAddr> {
    pc.iter().filter(|addr| !addr.is_loopback() && !addr.is_unspecified()).collect()
}

/// Root script: an nftables table that rejects the WSL gateway (but its DNS) and each of the
/// PC's own addresses, for the machine and its containers. Rebuilt on every run (it does not
/// survive a machine restart). The whole table goes to `nft -f` as one file: every rule
/// loads or none does, and nft names the line it refused. Then the rules are read back:
/// prints `ducky-host-rules:<loaded>:<wanted>`. The chains are `ducky_out` and `ducky_fwd`:
/// `fwd` alone is a word of nft's own (1.1.6 answers "syntax error, unexpected fwd"), which
/// stopped the old script after its first chain.
pub fn host_block_script(pc: &[IpAddr]) -> String {
    let rules: Vec<String> = dialable(pc)
        .into_iter()
        .map(|addr| match addr {
            IpAddr::V4(a) => format!("'ip daddr {a} reject'"),
            IpAddr::V6(a) => format!("'ip6 daddr {a} reject'"),
        })
        .collect();
    let own = if rules.is_empty() { String::new() } else { format!("printf '%s\\n' {}; ", rules.join(" ")) };
    format!(
        "gw=$(ip -4 route show default | awk '{{print $3; exit}}'); \
         rules() {{ if [ -n \"$gw\" ]; then printf '%s\\n' \"ip daddr $gw meta l4proto {{ tcp, udp }} th dport 53 accept\" \"ip daddr $gw reject\"; fi; {own}}}; \
         {{ printf '%s\\n' 'table inet ducky_host' 'delete table inet ducky_host' 'table inet ducky_host {{' 'chain ducky_out {{' 'type filter hook output priority 0; policy accept;'; rules; \
         printf '%s\\n' '}}' 'chain ducky_fwd {{' 'type filter hook forward priority 0; policy accept;'; rules; printf '%s\\n' '}}' '}}'; }} | nft -f - || exit 1; \
         echo \"ducky-host-rules:$(nft list table inet ducky_host | grep -c daddr):$(( $(rules | wc -l) * 2 ))\""
    )
}

/// `(loaded, wanted)` from what [`host_block_script`] printed.
pub fn host_rules(said: &str) -> Option<(usize, usize)> {
    let (loaded, wanted) = said.lines().find_map(|line| line.trim().strip_prefix("ducky-host-rules:"))?.split_once(':')?;
    Some((loaded.trim().parse().ok()?, wanted.trim().parse().ok()?))
}

/// Load the block and read it back: Ok(the rule count) only when every rule is in the
/// machine. A table with an empty chain is not a block.
async fn block_host(machine: &impl Machine, pc: &[IpAddr]) -> Result<usize, String> {
    let own = dialable(pc).len();
    if own == 0 {
        return Err("Windows listed none of the PC's own addresses".into());
    }
    let said = machine.sh(true, &host_block_script(pc)).await?;
    match host_rules(&said) {
        Some((loaded, wanted)) if loaded == wanted && loaded >= 2 * own => Ok(loaded),
        Some((loaded, wanted)) => Err(format!("{loaded} of {wanted} rules are loaded ({own} addresses, two chains)")),
        None => Err(format!("the rules could not be read back ({})", said.trim())),
    }
}

/// The VM status fields for one apply: `host_blocked` and why. A failure is never silent.
pub fn host_status(applied: Result<usize, String>) -> Value {
    match applied {
        Ok(count) => json!({"host_blocked": true, "host_block": format!("{count} rules reject the gateway and the PC's own addresses")}),
        Err(error) => json!({"host_blocked": false, "host_block": format!("the PC's addresses are not blocked from the VM: {error}")}),
    }
}

/// [`block_host`]; a machine it can't block is stopped (closed, not open): nothing runs in a
/// machine that can dial the PC.
async fn blocked_or_stopped(podman: &Podman) -> Value {
    let host = host_status(block_host(podman, &pc_addresses().await).await);
    if host["host_blocked"] != true {
        let _ = tokio::fs::remove_file(data_dir().join(READY)).await;
        let _ = podman.run(&podman.machine("stop"), 180).await;
    }
    host
}

/// The block again, for a machine an earlier run left running: its rules are only as good as
/// that run's.
pub async fn block_host_again() -> Value {
    let _held = LOCK.lock().await;
    match existing().await {
        Some(podman) => blocked_or_stopped(&podman).await,
        None => host_status(Err("Ducky's Podman machine is not set up yet".into())),
    }
}

/// The PC's own addresses (every adapter, the WSL one included).
async fn pc_addresses() -> Vec<IpAddr> {
    let mut command = tokio::process::Command::new(system32().join("WindowsPowerShell").join("v1.0").join("powershell.exe"));
    super::engine::no_window(command.as_std_mut());
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", "(Get-NetIPAddress).IPAddress"])
        // Its own modules, not PowerShell 7's, when Ducky was started from there.
        .env_remove("PSModulePath")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(30), command.output()).await {
        // ponytail: `%zone` suffixes (link-local v6) don't parse and are skipped; containers can't route to them anyway
        Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout).lines().filter_map(|line| line.trim().parse().ok()).collect(),
        _ => Vec::new(),
    }
}

struct Podman {
    exe: PathBuf,
    env: Vec<(String, String)>,
    name: String,
}

impl Podman {
    /// Runs podman; Ok(stdout) on success, else Err(the tail of what it said).
    async fn run(&self, args: &[String], seconds: u64) -> Result<String, String> {
        let mut command = tokio::process::Command::new(&self.exe);
        // stdin closed: a prompt podman would wait on gets end-of-input, never a hang.
        command.args(args).envs(call_env(&self.env, &self.name, args)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        super::engine::no_window(command.as_std_mut());
        let shown = args.iter().take(2).cloned().collect::<Vec<_>>().join(" ");
        let _held = super::docker_name::held_for(args);
        match tokio::time::timeout(Duration::from_secs(seconds), command.output()).await {
            Ok(Ok(out)) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
            Ok(Ok(out)) => {
                let said = format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
                let said = said.trim();
                Err(format!("podman {shown}: {}", said.chars().skip(said.chars().count().saturating_sub(600)).collect::<String>()))
            }
            Ok(Err(error)) => Err(format!("podman {shown}: {error}")),
            Err(_) => Err(format!("podman {shown} took longer than {seconds} s")),
        }
    }

    fn machine(&self, verb: &str) -> Vec<String> {
        vec!["machine".into(), verb.into(), self.name.clone()]
    }

    /// A shell command in the machine, always through `podman machine ssh`.
    async fn sh(&self, root: bool, script: &str) -> Result<String, String> {
        let mut args = self.machine("ssh");
        if root {
            args.push("sudo".into());
        }
        // ssh joins its arguments into one remote command line: the script travels quoted.
        args.extend(["sh".into(), "-c".into(), wsl::quote(script)]);
        self.run(&args, 120).await
    }

    async fn start(&self) -> Result<(), String> {
        match self.run(&start_args(&self.name), INIT_SECONDS).await {
            Err(error) if !error.contains("already running") => Err(error),
            _ => Ok(()),
        }
    }

    async fn restart(&self) -> Result<(), String> {
        self.run(&self.machine("stop"), 180).await?;
        self.start().await
    }

    /// After `wsl --update`: a machine the update already stopped answers its stop with an
    /// error, which is no reason to leave it down.
    async fn start_again(&self) -> Result<(), String> {
        let _ = self.run(&self.machine("stop"), 180).await;
        self.start().await
    }
}

/// Whether a `podman machine inspect` answer says the machine runs; an unread answer says not.
fn inspected_running(said: &Result<String, String>) -> bool {
    let Ok(text) = said else { return false };
    serde_json::from_str::<Value>(text.trim()).ok().and_then(|list| list[0]["State"].as_str().map(|state| state.eq_ignore_ascii_case("running"))).unwrap_or(false)
}

/// The environment of one podman call: container commands name Ducky's machine
/// (`CONTAINER_CONNECTION`); `podman machine …` calls don't take a connection.
pub fn call_env(env: &[(String, String)], name: &str, args: &[String]) -> Vec<(String, String)> {
    let mut all = env.to_vec();
    if args.first().map(String::as_str) != Some("machine") {
        all.push(("CONTAINER_CONNECTION".into(), name.into()));
    }
    all
}

/// `machine start` asks `[y/N]` about the default connection unless told (6.2.1's
/// `processSystemConnUpdate`): `--update-connection=false` answers no.
pub fn start_args(name: &str) -> Vec<String> {
    ["machine", "start", "--update-connection=false", name].map(String::from).into()
}

/// What S6.2c's steps need from the machine; a fake in tests.
trait Machine {
    /// `podman info` from the PC: the user's socket answers.
    async fn info(&self) -> Result<String, String>;
    async fn sh(&self, root: bool, script: &str) -> Result<String, String>;
    /// Running WSL distros other than this machine's.
    async fn others(&self) -> Vec<String>;
    /// A podman command from the PC (through the machine's socket).
    async fn podman(&self, args: &[&str]) -> Result<String, String>;
}

impl Machine for Podman {
    async fn info(&self) -> Result<String, String> {
        self.run(&["info".into()], 60).await
    }
    async fn sh(&self, root: bool, script: &str) -> Result<String, String> {
        Podman::sh(self, root, script).await
    }
    async fn others(&self) -> Vec<String> {
        let ours = format!("podman-{}", self.name);
        wsl::running_distros().await.into_iter().filter(|name| *name != ours).collect()
    }
    async fn podman(&self, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        self.run(&args, 120).await
    }
}

/// Bridge networks need these nftables modules; a rootless user can't load them (S1.5).
pub const FIB_MODULES: [&str; 4] = ["nft_fib", "nft_fib_ipv4", "nft_fib_ipv6", "nft_fib_inet"];

/// Root script: load each module; one that is built in passes, one that is absent is named.
pub fn fib_script() -> String {
    format!(
        "missing=''; for m in {}; do modprobe $m 2>/dev/null || [ -d /sys/module/$m ] || grep -qs \"/$m.ko\" /lib/modules/$(uname -r)/modules.builtin || missing=\"$missing $m\"; done; echo \"ducky-fib-missing:$missing\"",
        FIB_MODULES.join(" ")
    )
}

/// `(bridges_ready, reason)` from what [`fib_script`] printed.
pub fn bridges_from(said: &Result<String, String>) -> (bool, Option<String>) {
    let text = match said {
        Err(error) => return (false, Some(format!("Bridge networks are off: the module check failed ({error})."))),
        Ok(text) => text,
    };
    match text.lines().find_map(|line| line.trim().strip_prefix("ducky-fib-missing:")) {
        None => (false, Some("Bridge networks are off: the module check printed nothing.".into())),
        Some(missing) if missing.trim().is_empty() => (true, None),
        Some(missing) => (
            false,
            Some(format!("Bridge networks are off: this WSL kernel lacks {}. Containers still run on the default network.", missing.trim())),
        ),
    }
}

/// Root part of the hand start: the user's runtime folder, which a failed user session never made.
pub const HAND_START_ROOT: &str = "mkdir -p /run/user/1000 && chown 1000:1000 /run/user/1000 && chmod 700 /run/user/1000";
/// The user's engine without the systemd session another distro holds (S1.5: cgroupfs works).
///
/// WSL distros share one control-group tree, so a second distro with a uid-1000 systemd
/// session (another Podman machine, an Ubuntu with systemd) leaves this machine's
/// `user@1000.service` failed ("Failed to spawn executor: Device or resource busy"): no user
/// manager, no session bus. Podman's network helper starts its DNS server (aardvark-dns, for
/// every pod, stack and named network) with `systemd-run -q --scope --user <program> …`
/// whenever `systemd-run` is on PATH, which then fails with "Failed to connect to user scope
/// bus" and the container never starts. So this engine gets a stand-in first on its PATH
/// that drops the leading options and runs the program itself, as the helper does on a PC
/// without systemd. Only this hand-started engine has it; an engine in a working session
/// keeps the real one.
pub const HAND_START: &str = "export XDG_RUNTIME_DIR=/run/user/$(id -u); mkdir -p $XDG_RUNTIME_DIR/podman $XDG_RUNTIME_DIR/ducky-bin; printf '%s\\n' '#!/bin/sh' 'while [ $# -gt 0 ]; do case \"$1\" in -*) shift ;; *) break ;; esac; done' 'exec \"$@\"' > $XDG_RUNTIME_DIR/ducky-bin/systemd-run; chmod 755 $XDG_RUNTIME_DIR/ducky-bin/systemd-run; PATH=$XDG_RUNTIME_DIR/ducky-bin:$PATH setsid nohup podman --cgroup-manager=cgroupfs system service --time=0 unix://$XDG_RUNTIME_DIR/podman/podman.sock >/dev/null 2>&1 < /dev/null &";

/// The fix when another distro holds the session. Ducky never terminates a distro itself.
pub fn busy_answer(error: &str, others: &[String]) -> String {
    let last = error.lines().rev().map(str::trim).find(|line| !line.is_empty()).unwrap_or("no answer");
    let name = if others.is_empty() { "<the other distro>".to_string() } else { others.join(", ") };
    format!("The sandbox VM could not start its engine: another Linux distro on this PC holds the session ({last}). Close it with wsl --terminate {name}, then try again.")
}

/// User 1000's session bus: a manager that is `active` but has none can't start a container.
pub const SESSION_BUS: &str = "/run/user/1000/bus";

/// Shell function `w`: wait up to 10 s for `user@1000.service` to be `active` with its bus
/// at `bus`; a `failed` manager ends the wait. A restart answers before the manager is up
/// (S9.23: Podman then ran without it).
fn session_wait(bus: &str) -> String {
    format!(
        "w() {{ for i in 1 2 3 4 5 6 7 8 9 10; do s=$(systemctl is-active user@1000.service); [ \"$s\" = active ] && [ -e {bus} ] && return; [ \"$s\" = failed ] && return; sleep 1; done; }}"
    )
}

/// Prints `ducky-session: <is-active> <bus|nobus>`.
fn session_line(bus: &str) -> String {
    format!("echo ducky-session: $(systemctl is-active user@1000.service) $([ -e {bus} ] && echo bus || echo nobus)")
}

/// Root, read only: the user session's state line.
pub fn session_check() -> String {
    session_line(SESSION_BUS)
}

/// Root: restart a session that is not `active` with its bus (S1.13: this brought the socket
/// back on both machines). The old manager's processes are killed first: a start while its
/// cgroup still holds them fails "Failed to spawn executor: Device or resource busy" (S9.23).
/// Waits for `active` and the bus, then prints the state line. Sent only after
/// [`session_check`] said it is down: a live session's containers would die.
pub fn session_restart() -> String {
    format!(
        "{}; systemctl kill -s KILL user@1000.service; systemctl reset-failed user@1000.service; systemctl start user@1000.service; w; {}",
        session_wait(SESSION_BUS),
        session_line(SESSION_BUS)
    )
}

/// The `ducky-session:` line: Some(false) down (`failed`, or `active` without its bus, as
/// S9.23's `State=closing` session), Some(true) otherwise, None unread. A session that is
/// still `activating` (or `inactive`) is never called down: killing it would stop a start.
pub fn session_ok(said: &Result<String, String>) -> Option<bool> {
    let text = said.as_ref().ok()?;
    let line = text.lines().find_map(|line| line.trim().strip_prefix("ducky-session:"))?;
    let mut words = line.split_whitespace();
    let (state, bus) = (words.next().unwrap_or_default(), words.next() == Some("bus"));
    Some(!(state == "failed" || (state == "active" && !bus)))
}

/// What Podman says when the VM's user session (its manager or bus) went away under it.
pub fn session_lost(error: &str) -> bool {
    let error = error.to_lowercase();
    ["conmon exited prematurely", "conmon process killed", "sd-bus call", "failed to connect to user scope bus", "failed to connect to bus"]
        .iter()
        .any(|said| error.contains(said))
}

/// The named refusal for a user session that stays down, never conmon's or crun's words.
pub const SESSION_DOWN: &str = "The sandbox VM's user session stopped, so its containers can't start or stop. Start the VM again: Ducky restarts the session at start. If it keeps failing, restart WSL with wsl --shutdown, then start the VM again.";

/// Check the user session; down, one [`session_restart`]. Ok(true): it was restarted and is up.
async fn session_up(machine: &impl Machine) -> Result<bool, String> {
    if session_ok(&machine.sh(true, &session_check()).await) != Some(false) {
        return Ok(false);
    }
    match session_ok(&machine.sh(true, &session_restart()).await) {
        Some(false) => Err(SESSION_DOWN.into()),
        _ => Ok(true),
    }
}

/// Holds `pids_limit = 0` while the user session has no pids controller (see [`DELEGATION_SCRIPT`]).
pub const NO_PIDS_DROPIN: &str = "/etc/containers/containers.conf.d/50-ducky-no-pids-limit.conf";

/// Root, at machine start before the engine comes up. WSL can start `user@1000.service`
/// before systemd hands it its controllers (S9.23: `user-1000.slice/cgroup.subtree_control`
/// empty although the image's drop-in delegates memory, pids, cpu and io). crun then refuses
/// every container ("controller `pids` is not available"), the box image build first. When
/// pids, memory or cpu is missing, one daemon-reload and restart of that session hands them
/// over; the script then waits for it to be `active` with its bus, and a restart that left it
/// failed gets one reset-failed and start. Still no pids, Podman's default pids limit is
/// switched off by a drop-in so containers start and Ducky's watchdog holds the cap (as at
/// `Watched`). Delegation back: the drop-in goes. A tree with no such file (cgroup v1) is
/// left alone. Prints `ducky-delegated: <list>`.
pub fn delegation_script() -> String {
    delegation_script_at("/sys/fs/cgroup/user.slice/user-1000.slice/cgroup.subtree_control", NO_PIDS_DROPIN, SESSION_BUS)
}

/// [`delegation_script`] on the given files (a test runs it on its own).
fn delegation_script_at(subtree: &str, dropin: &str, bus: &str) -> String {
    format!(
        "f={subtree}; d={dropin}; {wait}; \
         has() {{ for c in $1; do grep -qw $c $f 2>/dev/null || return 1; done; }}; \
         if [ -f $f ] && ! has 'pids memory cpu'; then systemctl daemon-reload; systemctl restart user@1000.service; w; \
         [ \"$(systemctl is-active user@1000.service)\" = active ] || {{ systemctl reset-failed user@1000.service; systemctl start user@1000.service; w; }}; fi; \
         if [ ! -f $f ] || has pids; then rm -f $d; \
         else mkdir -p \"$(dirname $d)\" && printf '[containers]\\npids_limit = 0\\n' > $d; fi; \
         echo ducky-delegated: $(cat $f 2>/dev/null)",
        wait = session_wait(bus)
    )
}

/// The controllers [`delegation_script`] found in the end; None when it said nothing.
pub fn delegated(said: &Result<String, String>) -> Option<Vec<String>> {
    let text = said.as_ref().ok()?;
    let line = text.lines().find_map(|line| line.trim().strip_prefix("ducky-delegated:"))?;
    Some(line.split_whitespace().map(String::from).collect())
}

/// Up to three 1 s looks for `podman info` from the PC; Err is the last thing it said.
async fn answers(machine: &impl Machine) -> Result<(), String> {
    let mut last = String::new();
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        match machine.info().await {
            Ok(_) => return Ok(()),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Ready means `podman info` answered from the PC, never "the machine runs". When silent:
/// a user session that is down is restarted once; still silent, one hand-started service;
/// still silent, the busy-session answer when another distro may hold the session, else
/// [`SESSION_DOWN`] for a session that would not come back.
async fn engine_up(machine: &impl Machine) -> Result<(), String> {
    if machine.info().await.is_ok() {
        return Ok(());
    }
    let session = session_up(machine).await;
    if session == Ok(true) && answers(machine).await.is_ok() {
        return Ok(());
    }
    let _ = machine.sh(true, HAND_START_ROOT).await;
    let _ = machine.sh(false, HAND_START).await;
    match answers(machine).await {
        Ok(()) => Ok(()),
        Err(last) => {
            let others = machine.others().await;
            match session {
                Err(down) if others.is_empty() => Err(down),
                _ => Err(busy_answer(&last, &others)),
            }
        }
    }
}

/// The fib modules `fib_script` named as absent (S1.9: this WSL kernel has no `nft_fib_inet`).
pub fn absent_modules(said: &Result<String, String>) -> Vec<String> {
    said.as_ref()
        .ok()
        .and_then(|text| text.lines().find_map(|line| line.trim().strip_prefix("ducky-fib-missing:")))
        .map(|missing| missing.split_whitespace().map(String::from).collect())
        .unwrap_or_default()
}

pub const NO_FIREWALL_DROPIN: &str = "/etc/containers/containers.conf.d/50-ducky-no-firewall.conf";

/// Root script: write the drop-in once. Prints `ducky-dropin-new` only when it changed.
pub fn no_firewall_script() -> String {
    let body = "[network]\nfirewall_driver=\"none\"\n";
    format!(
        "mkdir -p /etc/containers/containers.conf.d; if [ \"$(cat {NO_FIREWALL_DROPIN} 2>/dev/null)\" = \"$(printf '%s' '{}')\" ]; then echo ducky-dropin-kept; else printf '%s' '{}' > {NO_FIREWALL_DROPIN} && echo ducky-dropin-new; fi",
        body.trim_end(),
        body
    )
}

/// User script: stop the engine so it reads the drop-in; [`engine_up`] starts it again.
/// `[s]ervice`: `pkill -f` reads whole command lines, and the shell running this script has
/// the pattern in its own; written plainly it matched and killed that shell (exit 127)
/// before the socket was started again.
pub const STOP_ENGINE: &str = "systemctl --user stop podman.service podman.socket 2>/dev/null; pkill -u $(id -u) -f 'podman.* system [s]ervice' 2>/dev/null; systemctl --user start podman.socket 2>/dev/null; true";

/// The network `no_firewall_mode` creates and removes to prove bridges work.
pub const PROBE_NETWORK: &str = "ducky-probe";

/// User script: without Podman's firewall nothing stops one bridge network reaching another,
/// so Ducky drops whatever is routed between two Podman bridges in the rootless network
/// namespace. Traffic inside one bridge is switched, not routed, and stays. Prints
/// `ducky-bridges-isolated` when in place.
pub const BETWEEN_BRIDGES_SCRIPT: &str = "podman unshare --rootless-netns sh -c \"nft delete table inet ducky_bridges 2>/dev/null; nft add table inet ducky_bridges && nft add chain inet ducky_bridges ducky_fwd '{ type filter hook forward priority -10; policy accept; }' && nft add rule inet ducky_bridges ducky_fwd iifname 'podman*' oifname 'podman*' drop && echo ducky-bridges-isolated\"";

/// S6.2d: on a kernel without a fib module, run Podman without its firewall, prove a
/// network can be made, and put Ducky's between-bridges drop in place. Any step failing
/// leaves bridges off (closed, not open).
async fn no_firewall_mode(machine: &impl Machine) -> (bool, Option<String>) {
    let off = |why: String| (false, Some(format!("Bridge networks are off: {why}")));
    match machine.sh(true, &no_firewall_script()).await {
        Err(error) => return off(format!("the no-firewall setting could not be written ({error}).")),
        Ok(said) if said.contains("ducky-dropin-new") => {
            let _ = machine.sh(false, STOP_ENGINE).await;
            if let Err(error) = engine_up(machine).await {
                return off(error);
            }
        }
        Ok(_) => {}
    }
    let _ = machine.podman(&["network", "rm", "-f", PROBE_NETWORK]).await;
    if let Err(error) = machine.podman(&["network", "create", PROBE_NETWORK]).await {
        return off(format!("a test network could not be made ({error})."));
    }
    let _ = machine.podman(&["network", "rm", "-f", PROBE_NETWORK]).await;
    match machine.sh(false, BETWEEN_BRIDGES_SCRIPT).await {
        Ok(said) if said.contains("ducky-bridges-isolated") => (true, Some("no-firewall mode".into())),
        Ok(said) => off(format!("Ducky could not keep networks apart ({}).", said.trim())),
        Err(error) => off(format!("Ducky could not keep networks apart ({error}).")),
    }
}

/// What a podman client says when the machine's engine is gone (S1.9: another machine's
/// teardown killed `user@1000.service`).
pub fn engine_unreachable(error: &str) -> bool {
    let error = error.to_lowercase();
    ["cannot connect to podman", "unable to connect to podman", "podman.sock: connect"].iter().any(|said| error.contains(said))
}

/// Run a container command; when it can't reach the engine, clear `ready` (so status doesn't
/// claim a live engine), bring the engine back once with [`engine_up`] and run it once more.
async fn with_live_engine<T, F, Fut>(machine: &impl Machine, ready: &Path, mut run: F) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    match run().await {
        Err(error) if engine_unreachable(&error) => {
            let _ = tokio::fs::remove_file(ready).await;
            engine_up(machine).await?;
            let _ = tokio::fs::write(ready, "").await;
            run().await
        }
        other => other,
    }
}

/// Ducky's machine as `ensure_ready` last left it, or None before the first setup.
async fn existing() -> Option<Podman> {
    let data = data_dir();
    let exe = PathBuf::from(tokio::fs::read_to_string(data.join(EXE)).await.ok()?.trim());
    let name = tokio::fs::read_to_string(data.join(NAME)).await.ok()?.trim().to_string();
    let bin = exe.parent()?.to_path_buf();
    Some(Podman { env: machine_env(&data, &bin), exe, name })
}

/// For container commands (S7.x): run `args` against Ducky's machine; a dead engine is
/// restarted once (and the ready marker cleared meanwhile) before the answer.
pub async fn podman_cmd(args: &[&str]) -> Result<String, String> {
    let Some(podman) = existing().await else {
        return Err("Ducky's Podman machine is not set up yet.".into());
    };
    let ready = data_dir().join(READY);
    // Podman::run adds CONTAINER_CONNECTION=<machine> to these calls.
    with_live_engine(&podman, &ready, || Machine::podman(&podman, args)).await
}

/// Mount `root` at `/ducky/data` (after every start: nothing in the machine mounts it at
/// boot), show it to rootless Podman's own namespace, then check there. True when it is
/// mounted and no drive of the PC is. May stop the engine: call before [`engine_up`].
async fn mount_data(machine: &impl Machine, root: &Path) -> bool {
    let (Some(script), Some(share), Some(marker)) = (wsl::mount_script(root), wsl::share_mount_script(root, STOP_ENGINE), wsl::mount_marker(root)) else {
        return false;
    };
    // What tells this folder's mount from another data root's (`wsl::mount_marker`).
    let _ = tokio::fs::write(&marker, b"").await;
    if machine.sh(true, &script).await.is_err() {
        return false;
    }
    // Its own exit says little (it stops things on the way); the check below decides.
    let _ = machine.sh(false, &share).await;
    drives_hidden(&machine.sh(false, &wsl::check_script()).await)
}

/// Once per machine: turn the automount of every drive off; if the check after the restart
/// fails, put automount back. True when the drives are hidden.
async fn hide_drives(podman: &Podman, root: &Path) -> bool {
    if podman.sh(true, wsl::ONE_FOLDER_SCRIPT).await.is_ok() && podman.restart().await.is_ok() && mount_data(podman, root).await {
        return true;
    }
    let _ = podman.sh(true, wsl::RESTORE_SCRIPT).await;
    let _ = podman.restart().await;
    false
}

/// WSL ignores `machine init --cpus/--memory` (S1.5 saw 8 CPUs and 11.9 GB): Windows holds them.
pub const LIMITS_NOTE: &str = "Windows holds this machine's CPU and memory (WSL ignores Podman's --cpus and --memory).";

/// S6.2: Podman's zip, then Ducky's machine (created once, started when stopped), drives
/// hidden once, bridge modules loaded and host addresses rejected every time, the engine
/// checked (hand-started once when another distro holds the session). Answers like
/// `runtimes::setup` plus `drives_hidden`, `host_blocked`, `bridges_ready`; without WSL 2 it
/// answers S8.5's reason and tries nothing. A machine whose host block is not in place is
/// stopped and the answer is not ok. Only Ducky's own machine is touched.
pub async fn ensure_ready() -> Value {
    let _held = LOCK.lock().await;
    let wsl_state = wsl::state().await;
    if let Err(reason) = wsl::gate(wsl_state) {
        return json!({"ok": false, "runtime": "podman", "error": reason, "wsl": wsl_state.label()});
    }
    if let Some(reason) = missing_tool(&system32()) {
        return json!({"ok": false, "runtime": "podman", "error": reason});
    }
    let zip = runtimes::setup_pinned("podman").await;
    if zip["ok"] != true {
        return zip;
    }
    let bin = Path::new(zip["path"].as_str().unwrap_or_default()).join("usr").join("bin");
    let data = data_dir();
    for sub in ["home", "data", "temp", "appdata"] {
        let _ = tokio::fs::create_dir_all(data.join(sub)).await;
    }
    let at = data.clone();
    let name = tokio::task::spawn_blocking(move || machine_name(&at)).await.unwrap_or_default();
    let podman = Podman { exe: bin.join("podman.exe"), env: machine_env(&data, &bin), name };
    let made = podman.run(&podman.machine("inspect"), 60).await.is_ok();
    let up = if made { podman.start().await } else { podman.run(&init_args(&podman.name), INIT_SECONDS).await.map(|_| ()) };
    if let Err(error) = up {
        return json!({"ok": false, "runtime": "podman", "error": format!("Setting up Ducky's Podman machine failed: {error}")});
    }
    let root = paths::root();
    // The sandboxes folder is under the sandbox base: that base is made private first.
    let under = root.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || paths::private_base_first(&under)).await.map_err(|error| error.to_string()).and_then(|made| made) {
        return json!({"ok": false, "runtime": "podman", "error": error});
    }
    // drvfs mounts a folder that is there.
    let _ = tokio::fs::create_dir_all(&root).await;
    let marked = tokio::fs::read_to_string(data.join(MOUNTS)).await.unwrap_or_default();
    let hidden = match marked.trim() {
        ONE_FOLDER => mount_data(&podman, &root).await,
        AUTOMOUNT_KEPT => false,
        _ => {
            let hidden = hide_drives(&podman, &root).await;
            let _ = tokio::fs::write(data.join(MOUNTS), if hidden { ONE_FOLDER } else { AUTOMOUNT_KEPT }).await;
            hidden
        }
    };
    if !hidden {
        // The drives show (reported as `drives_hidden: false`); Ducky's folder still has its one place.
        let _ = mount_data(&podman, &root).await;
    }
    let fib = podman.sh(true, &fib_script()).await;
    let (mut bridges, mut bridges_why) = bridges_from(&fib);
    let host = blocked_or_stopped(&podman).await;
    if host["host_blocked"] != true {
        return json!({
            "ok": false, "runtime": "podman", "machine": podman.name, "drives_hidden": hidden,
            "host_blocked": false, "host_block": host["host_block"],
            "error": format!("Ducky's Linux VM was stopped: {}.", host["host_block"].as_str().unwrap_or_default()),
        });
    }
    // Before the engine: a session restart here stops it, and engine_up brings it back.
    let controllers = delegated(&podman.sh(true, &delegation_script()).await);
    // Every start: a session left down (S9.23: `failed` after a restart, `closing` without its
    // bus) is restarted once, even while the engine still answers; engine_up names what stays down.
    let _ = session_up(&podman).await;
    if let Err(answer) = engine_up(&podman).await {
        return json!({"ok": false, "runtime": "podman", "machine": podman.name, "error": answer});
    }
    if !absent_modules(&fib).is_empty() {
        // Rebuilt with the host table on every run: the rootless namespace's rules don't last.
        (bridges, bridges_why) = no_firewall_mode(&podman).await;
    }
    // S7.11: short image names resolve through docker.io inside the machine (FROM lines too).
    let registries = podman.sh(true, &super::names::setup_script()).await.is_ok();
    let ceiling = wsl_ceiling().await;
    let wsl_version = wsl::version().await;
    let _ = tokio::fs::write(data.join(EXE), podman.exe.to_string_lossy().as_bytes()).await;
    let _ = tokio::fs::write(data.join(READY), &podman.name).await;
    json!({
        "ok": true, "runtime": "podman", "path": podman.exe.to_string_lossy(), "version": wsl::PODMAN_VERSION,
        "machine": podman.name, "drives_hidden": hidden, "host_blocked": true, "host_block": host["host_block"],
        "bridges_ready": bridges, "bridges_why": bridges_why, "limits": LIMITS_NOTE, "already": made,
        "registries": registries,
        // The user session's cgroup controllers after the delegation check (null: not read).
        "controllers": controllers,
        "ceiling": {"memory_mb": ceiling.memory_mb, "cpus": ceiling.cpus, "from_wslconfig": ceiling.from_wslconfig},
        "capabilities": wsl::capabilities(true, wsl_version),
    })
}

/// The PC's memory in MB (0 when Windows doesn't say).
fn pc_memory_mb() -> u64 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: a zeroed struct with its length set, filled by Windows.
        unsafe {
            let mut status: MEMORYSTATUSEX = std::mem::zeroed();
            status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut status) != 0 {
                return status.ullTotalPhys / (1024 * 1024);
            }
        }
    }
    0
}

/// WSL's real ceiling for the machine: the person's `.wslconfig` is read, never written.
pub async fn wsl_ceiling() -> wsl::Ceiling {
    let threads = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1);
    let config = match std::env::var_os("USERPROFILE") {
        Some(home) => tokio::fs::read_to_string(PathBuf::from(home).join(".wslconfig")).await.ok(),
        None => None,
    };
    wsl::effective_ceiling(pc_memory_mb(), threads, config.as_deref())
}

/// S8.35 Update WSL, routed to Ducky's machine only: `wsl --update` (the person's click). The
/// update stops the distros that run and starts none of them, so Ducky's own machine is started
/// again onto the new WSL: once, and only when it ran before. Never `wsl --shutdown`, never
/// another distro, never `.wslconfig`. A refused or failed update leaves the machine as it was.
pub async fn update_wsl(click: &wsl::LocalClick) -> Value {
    let podman = existing().await;
    let ran = match &podman {
        Some(podman) => inspected_running(&podman.run(&podman.machine("inspect"), 60).await),
        None => false,
    };
    let answer = wsl::update_wsl(click).await;
    after_update(answer, ran, || async {
        match &podman {
            Some(podman) => podman.start_again().await.is_ok(),
            None => false,
        }
    })
    .await
}

/// The update's answer with `machine_restarted`: `restart` runs once, only after an update that
/// went through and only for a machine that ran before it.
async fn after_update<F: std::future::Future<Output = bool>>(mut answer: Value, ran: bool, restart: impl FnOnce() -> F) -> Value {
    if answer["ok"] != true {
        return answer;
    }
    answer["machine_restarted"] = json!(ran && restart().await);
    answer
}

/// S6.2's name for the same step: the zip, then the machine.
pub async fn setup_windows() -> Value {
    ensure_ready().await
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-vmwin-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn machine_init_is_rootless_with_its_limits() {
        let args = init_args("uefn-ducky-1a2b3c4d");
        assert_eq!(args, ["machine", "init", "uefn-ducky-1a2b3c4d", "--now", "--cpus", "2", "--memory", "2048", "--disk-size", "20"]);
        assert!(!args.iter().any(|arg| arg.contains("rootful") || arg.contains("privileged") || arg.starts_with("-v") || arg == "--volume"));
    }

    #[test]
    fn podman_gets_a_private_profile() {
        let data = data_dir();
        assert!(!paths::is_inside(&data, &paths::root()));
        let env = machine_env(&data, Path::new(r"C:\tools\podman\usr\bin"));
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap();
        for (key, sub) in [("USERPROFILE", "home"), ("HOME", "home"), ("XDG_DATA_HOME", "data"), ("TEMP", "temp")] {
            assert_eq!(get(key), data.join(sub).to_string_lossy(), "{key}");
        }
        // A Windows PATH: `C:\…` holds the separator of every other OS, where it can't be joined.
        if cfg!(windows) {
            assert!(get("PATH").contains("OpenSSH") && get("PATH").starts_with(r"C:\tools\podman\usr\bin"));
        }
        // `podman compose` runs Ducky's pinned compose, never one the PC's PATH holds (Docker Desktop's).
        let provider = get(super::super::compose::PROVIDER_ENV);
        assert!(std::path::Path::new(&provider).starts_with(super::super::compose::compose_root()), "{provider}");
        for env in [super::super::cluster::podman_env(&data, Path::new("bin")), super::super::rootless::linux_podman_env(Path::new("c.conf"))] {
            assert!(env.iter().any(|(k, v)| k == super::super::compose::PROVIDER_ENV && *v == provider), "{env:?}");
        }
        let system = scratch();
        assert_eq!(missing_tool(&system), wsl::WslState::NotInstalled.reason());
        std::fs::write(system.join("wsl.exe"), "").unwrap();
        assert_eq!(missing_tool(&system), Some(NEEDS_OPENSSH));
        std::fs::create_dir_all(system.join("OpenSSH")).unwrap();
        std::fs::write(system.join("OpenSSH").join("ssh-keygen.exe"), "").unwrap();
        assert_eq!(missing_tool(&system), None);
        let _ = std::fs::remove_dir_all(system);
    }

    #[test]
    fn the_machine_name_is_unique_per_install() {
        let (one, two) = (scratch(), scratch());
        let first = machine_name(&one);
        assert!(first.starts_with("uefn-ducky-") && first.len() == "uefn-ducky-".len() + 8, "{first}");
        assert_eq!(machine_name(&one), first, "kept once made");
        assert_ne!(machine_name(&two), first);
        std::fs::write(one.join(NAME), "Bad Name; rm").unwrap();
        assert!(machine_name(&one).starts_with("uefn-ducky-"));
        let _ = (std::fs::remove_dir_all(one), std::fs::remove_dir_all(two));
    }

    #[test]
    fn a_folder_removed_outside_gets_the_remembered_name_back() {
        let data = scratch();
        let first = machine_name(&data);
        // Another process removed the VM: the whole folder went, the name with it.
        std::fs::remove_dir_all(&data).unwrap();
        keep_name(&data, &first);
        assert_eq!(machine_name(&data), first, "set-up makes the machine the engine looks for");
        // A kept valid name is never overwritten; a bad remembered one is never written.
        keep_name(&data, "uefn-ducky-other");
        assert_eq!(machine_name(&data), first);
        let fresh = scratch();
        keep_name(&fresh, "Bad Name; rm");
        assert!(!fresh.join(NAME).exists());
        let _ = (std::fs::remove_dir_all(data), std::fs::remove_dir_all(fresh));
    }

    #[test]
    fn drives_hidden_is_false_when_the_check_fails() {
        assert!(drives_hidden(&Ok("ducky-one-folder\n".into())));
        assert!(!drives_hidden(&Ok(String::new())));
        assert!(!drives_hidden(&Err("podman machine: exit 1".into())));
    }

    #[test]
    fn host_addresses_are_rejected() {
        let pc: Vec<IpAddr> = ["192.168.86.231", "172.27.240.1", "127.0.0.1", "0.0.0.0", "fd00::5"].iter().map(|a| a.parse().unwrap()).collect();
        let script = host_block_script(&pc);
        for rule in ["'ip daddr 192.168.86.231 reject'", "'ip daddr 172.27.240.1 reject'", "'ip6 daddr fd00::5 reject'", "\"ip daddr $gw reject\"", "th dport 53 accept"] {
            assert!(script.contains(rule), "{rule}");
        }
        assert!(!script.contains("127.0.0.1") && !script.contains("0.0.0.0"));
        // Both chains get the same rules, loaded as one file (all or none), then read back.
        assert!(script.contains("'chain ducky_out {' 'type filter hook output") && script.contains("'chain ducky_fwd {' 'type filter hook forward"));
        // `fwd` is nft's own word: a chain of that name is a syntax error (the old script's stop).
        for script in [script.as_str(), BETWEEN_BRIDGES_SCRIPT] {
            assert!(!script.contains("chain fwd") && !script.contains(" fwd "), "{script}");
        }
        assert_eq!(script.matches("; rules; ").count(), 2, "{script}");
        assert!(script.contains("| nft -f - || exit 1") && script.contains("grep -c daddr") && !script.contains('\n'));
        assert_eq!(script.matches('{').count(), script.matches('}').count());
    }

    #[tokio::test]
    async fn duckys_folder_is_mounted_at_a_neutral_place_after_every_start() {
        let root = Path::new(r"C:\Users\Ada\AppData\Local\UEFN-Ducky\sandboxes");
        let fake = Fake::with(vec![Ok("up".into())], Box::new(|root, _: &str| Ok(if root { String::new() } else { "ducky-one-folder\n".into() })));
        assert!(mount_data(&fake, root).await);
        let scripts = fake.scripts();
        assert_eq!(scripts.len(), 3);
        assert!(scripts[0].0 && scripts[0].1.contains("mount -t drvfs") && scripts[0].1.contains(" /ducky/data;"), "{scripts:?}");
        // Containers bind from rootless Podman's namespace: shown there, and checked there.
        assert_eq!(scripts[1], (false, wsl::share_mount_script(root, STOP_ENGINE).unwrap()));
        assert!(scripts[1].1.contains("podman system migrate") && scripts[1].1.contains("stop podman.service"));
        // The stop must not match its own shell's command line.
        assert!(STOP_ENGINE.contains("-f 'podman.* system [s]ervice'") && !STOP_ENGINE.contains("system service"));
        assert_eq!(scripts[2], (false, wsl::check_script()));
        assert!(scripts[2].1.starts_with("podman unshare sh -c "));
        for (_, script) in &scripts {
            assert!(!script.contains("/mnt/c/Users") && !script.contains("fstab"), "{script}");
        }
        // A drive still mounted, or a failed mount: not hidden.
        let shown = Fake::new(vec![Ok("up".into())], Ok(String::new()));
        assert!(!mount_data(&shown, root).await);
        let failed = Fake::new(vec![Ok("up".into())], Err("mount: wrong fs type".into()));
        assert!(!mount_data(&failed, root).await);
        assert_eq!(failed.scripts().len(), 1, "no check after a failed mount");
        assert!(!mount_data(&fake, Path::new(r"\\server\share")).await);
        // An earlier Ducky's marker is not this one's: that machine is set up once more.
        assert!(!["one-folder", "automount"].contains(&ONE_FOLDER) && ONE_FOLDER != AUTOMOUNT_KEPT);
        let source = include_str!("windows.rs");
        let body = &source[source.find("pub async fn ensure_ready").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.find("create_dir_all(&root)").unwrap() < body.find("mount_data(&podman, &root)").unwrap());
        assert!(body.find("mount_data(&podman, &root)").unwrap() < body.find("blocked_or_stopped(&podman)").unwrap());
        assert!(body.rfind("mount_data(&podman, &root)").unwrap() < body.find("engine_up(&podman)").unwrap(), "the engine it may stop is brought up after");
    }

    #[tokio::test]
    async fn an_empty_chain_is_not_a_block() {
        let pc: Vec<IpAddr> = ["192.168.86.231", "172.27.240.1", "127.0.0.1"].iter().map(|a| a.parse().unwrap()).collect();
        let says = |said: Result<&'static str, &'static str>| Fake::new(vec![Ok("up".into())], said.map(String::from).map_err(String::from));
        // Two addresses and the gateway's two rules, in two chains.
        assert_eq!(block_host(&says(Ok("ducky-host-rules:8:8\n")), &pc).await, Ok(8));
        assert_eq!(block_host(&says(Ok("ducky-host-rules:4:4\n")), &pc).await, Ok(4), "no gateway: the addresses alone");
        for (said, why) in [
            (Ok("ducky-host-rules:0:8\n"), "0 of 8 rules"),
            (Ok("ducky-host-rules:4:8\n"), "4 of 8 rules"),
            (Ok("ducky-host-rules:2:2\n"), "2 of 2 rules"),
            (Ok(""), "could not be read back"),
            (Err("podman machine ssh: /dev/stdin:6:1-28: Error: Could not process rule"), "/dev/stdin:6"),
        ] {
            let answer = host_status(block_host(&says(said), &pc).await);
            assert_eq!(answer["host_blocked"], false, "{said:?}");
            assert!(answer["host_block"].as_str().unwrap().contains(why), "{answer}");
        }
        // No address listed: nothing is sent and it is not a block.
        let silent = says(Ok("ducky-host-rules:4:4\n"));
        assert!(block_host(&silent, &["127.0.0.1".parse().unwrap()]).await.unwrap_err().contains("none of the PC's own addresses"));
        assert!(silent.scripts().is_empty());
        assert_eq!(host_status(Ok(8))["host_blocked"], true);
        // ensure_ready answers before the engine is brought up, and never ok.
        let source = include_str!("windows.rs");
        let body = &source[source.find("pub async fn ensure_ready").unwrap()..];
        let refused = body.find("if host[\"host_blocked\"] != true").unwrap();
        assert!(refused < body.find("engine_up(&podman)").unwrap() && body[refused..].find("\"ok\": false").unwrap() < 200);
    }

    #[test]
    fn wsl_exec_is_never_used() {
        let exec = ["--", "exec"].concat();
        let distro = ["\"-", "d\""].concat();
        for source in [include_str!("windows.rs"), include_str!("../wsl.rs")] {
            assert!(!source.contains(&exec) && !source.contains(&distro));
        }
        assert!(include_str!("windows.rs").contains("self.machine(\"ssh\")"));
    }

    /// Answers `info` from `infos` in turn (the last one repeats) and records every script.
    type Says = Box<dyn Fn(bool, &str) -> Result<String, String> + Send + Sync>;

    struct Fake {
        infos: std::sync::Mutex<Vec<Result<String, String>>>,
        sh_says: Says,
        scripts: std::sync::Mutex<Vec<(bool, String)>>,
        calls: std::sync::Mutex<Vec<String>>,
        /// What `others` answers (Ubuntu-24.04 unless a test empties it).
        others: Vec<String>,
    }

    impl Fake {
        fn new(infos: Vec<Result<String, String>>, said: Result<String, String>) -> Self {
            Self::with(infos, Box::new(move |_, _| said.clone()))
        }
        fn with(infos: Vec<Result<String, String>>, sh_says: Says) -> Self {
            Fake { infos: std::sync::Mutex::new(infos), sh_says, scripts: Default::default(), calls: Default::default(), others: vec!["Ubuntu-24.04".into()] }
        }
        fn scripts(&self) -> Vec<(bool, String)> {
            self.scripts.lock().unwrap().clone()
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Machine for Fake {
        async fn info(&self) -> Result<String, String> {
            let mut infos = self.infos.lock().unwrap();
            if infos.len() > 1 { infos.remove(0) } else { infos[0].clone() }
        }
        async fn sh(&self, root: bool, script: &str) -> Result<String, String> {
            self.scripts.lock().unwrap().push((root, script.to_string()));
            (self.sh_says)(root, script)
        }
        async fn others(&self) -> Vec<String> {
            self.others.clone()
        }
        async fn podman(&self, args: &[&str]) -> Result<String, String> {
            self.calls.lock().unwrap().push(args.join(" "));
            Ok(String::new())
        }
    }

    /// The machine of S1.9: no nft_fib_inet; the drop-in is new; the between-bridges drop
    /// prints `isolated` (or not).
    fn s19(isolated: bool) -> Says {
        Box::new(move |_, script: &str| {
            Ok(if script.contains("firewall_driver") {
                "ducky-dropin-new".into()
            } else if script.contains("ducky_bridges") && isolated {
                "ducky-bridges-isolated".into()
            } else if script.contains("ducky_bridges") {
                "Error: could not join the rootless network namespace".into()
            } else {
                String::new()
            })
        })
    }

    #[tokio::test]
    async fn a_kernel_without_fib_inet_gets_no_firewall_mode() {
        let fib = Ok("ducky-fib-missing: nft_fib_inet\n".to_string());
        assert_eq!(absent_modules(&fib), ["nft_fib_inet"]);
        assert!(absent_modules(&Ok("ducky-fib-missing:\n".into())).is_empty());
        let fake = Fake::with(vec![Ok("up".into())], s19(true));
        assert_eq!(no_firewall_mode(&fake).await, (true, Some("no-firewall mode".into())));
        let scripts = fake.scripts();
        assert!(scripts[0].0 && scripts[0].1.contains(NO_FIREWALL_DROPIN) && scripts[0].1.contains("firewall_driver=\"none\""));
        assert!(scripts.iter().any(|(root, s)| !root && s == STOP_ENGINE), "the engine restarts once to read it");
        assert!(fake.calls().contains(&format!("network create {PROBE_NETWORK}")));
        assert_eq!(fake.calls().last().unwrap(), &format!("network rm -f {PROBE_NETWORK}"));
        // Idempotent: a kept drop-in restarts nothing.
        let kept = Fake::with(vec![Ok("up".into())], Box::new(|_, s: &str| Ok(if s.contains("ducky_bridges") { "ducky-bridges-isolated" } else { "ducky-dropin-kept" }.into())));
        assert!(no_firewall_mode(&kept).await.0);
        assert!(!kept.scripts().iter().any(|(_, s)| s == STOP_ENGINE));
        let source = include_str!("windows.rs");
        let body = &source[source.find("pub async fn ensure_ready").unwrap()..];
        assert!(body.find("no_firewall_mode(&podman)").unwrap() < body.find("data.join(READY)").unwrap());
    }

    #[tokio::test]
    async fn no_firewall_mode_adds_the_between_bridges_drop() {
        let fake = Fake::with(vec![Ok("up".into())], s19(true));
        assert!(no_firewall_mode(&fake).await.0);
        let drop = fake.scripts().into_iter().find(|(_, s)| s == BETWEEN_BRIDGES_SCRIPT).expect("the drop is placed");
        assert!(!drop.0, "rootless namespace: the user, not root");
        assert!(BETWEEN_BRIDGES_SCRIPT.contains("podman unshare --rootless-netns"));
        assert!(BETWEEN_BRIDGES_SCRIPT.contains("hook forward") && BETWEEN_BRIDGES_SCRIPT.contains("iifname 'podman*' oifname 'podman*' drop"));
        assert!(BETWEEN_BRIDGES_SCRIPT.contains("nft delete table inet ducky_bridges"), "rebuilt, never stacked");
    }

    #[tokio::test]
    async fn an_unplaceable_drop_keeps_bridges_off() {
        let fake = Fake::with(vec![Ok("up".into())], s19(false));
        let (ready, why) = no_firewall_mode(&fake).await;
        assert!(!ready);
        assert!(why.unwrap().contains("could not keep networks apart"));
        let refused = Fake::with(vec![Ok("up".into())], Box::new(|_, _: &str| Err("sudo: exit 1".into())));
        assert!(!no_firewall_mode(&refused).await.0);
    }

    #[tokio::test]
    async fn a_dead_engine_is_restarted_once() {
        let dir = scratch();
        let ready = dir.join(READY);
        std::fs::write(&ready, "m").unwrap();
        let fake = Fake::new(vec![Err("down".into()), Ok("up".into())], Ok(String::new()));
        let runs = std::sync::atomic::AtomicU32::new(0);
        let answer = with_live_engine(&fake, &ready, || {
            let n = runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async move {
                if n == 0 { Err("Cannot connect to Podman. Please verify your connection".to_string()) } else { Ok("ran".to_string()) }
            }
        })
        .await;
        assert_eq!(answer, Ok("ran".into()));
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(fake.scripts().iter().filter(|(_, s)| s == HAND_START).count(), 1, "engine_up once");
        assert!(ready.is_file(), "marked ready again once it answers");
        // Any other error is answered as it is, nothing restarted.
        let other = Fake::new(vec![Ok("up".into())], Ok(String::new()));
        let said: Result<String, String> = with_live_engine(&other, &ready, || async { Err("Error: no such image".to_string()) }).await;
        assert_eq!(said.unwrap_err(), "Error: no such image");
        assert!(other.scripts().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_fib_modules_are_loaded_before_the_first_container() {
        let fake = Fake::new(vec![Ok("up".into())], Ok("ducky-fib-missing:\n".into()));
        assert_eq!(bridges_from(&Machine::sh(&fake, true, &fib_script()).await), (true, None));
        let scripts = fake.scripts();
        assert_eq!(scripts.len(), 1);
        assert!(scripts[0].0, "modprobe needs root");
        for module in FIB_MODULES {
            assert!(scripts[0].1.contains(module), "{module}");
        }
        // ensure_ready loads them before it reports the machine ready.
        let source = include_str!("windows.rs");
        let body = &source[source.find("pub async fn ensure_ready").unwrap()..];
        assert!(body.find("podman.sh(true, &fib_script())").unwrap() < body.find("data.join(READY)").unwrap());
    }

    #[test]
    fn a_missing_module_is_tolerated_and_reported() {
        let (ready, why) = bridges_from(&Ok("ducky-fib-missing: nft_fib_inet\n".into()));
        assert!(!ready);
        assert!(why.unwrap().contains("nft_fib_inet"));
        assert!(fib_script().contains("/sys/module/$m") && fib_script().contains("modules.builtin"));
        assert!(!bridges_from(&Err("ssh: exit 1".into())).0);
        assert!(!bridges_from(&Ok(String::new())).0);
    }

    #[test]
    fn a_session_without_pids_is_restarted_once_then_runs_without_a_pids_limit() {
        // Runs the real script on scratch files, with a `systemctl` stand-in (a shell function,
        // so no PATH is needed) that records its calls. `is-active` says `activating` for its
        // first two looks, then what the state file holds: `restart` writes `after` there, and
        // `start` writes `active`.
        let dir = std::env::temp_dir().join(format!("ducky-delegation-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (calls, polls, state, bus) = (dir.join("calls"), dir.join("polls"), dir.join("state"), dir.join("bus"));
        std::fs::write(&bus, "").unwrap();
        let (subtree, dropin) = (dir.join("subtree_control"), dir.join("conf.d").join("50-no-pids.conf"));
        let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
        let run = |control: Option<&str>, after: &str| -> Option<(Result<String, String>, String, usize)> {
            let _ = (std::fs::remove_file(&calls), std::fs::remove_file(&polls));
            std::fs::write(&state, "active\n").unwrap();
            match control {
                Some(text) => std::fs::write(&subtree, text).unwrap(),
                None => {
                    let _ = std::fs::remove_file(&subtree);
                }
            }
            let (c, p, s) = (slash(&calls), slash(&polls), slash(&state));
            let stand_in = format!(
                "systemctl() {{ case \"$1\" in \
                 is-active) echo x >> '{p}'; [ $(wc -l < '{p}') -ge 3 ] && cat '{s}' || echo activating;; \
                 restart) echo \"$*\" >> '{c}'; echo {after} > '{s}';; \
                 start) echo \"$*\" >> '{c}'; echo active > '{s}';; \
                 *) echo \"$*\" >> '{c}';; esac; }}"
            );
            let script = format!("{stand_in}; {}", delegation_script_at(&slash(&subtree), &slash(&dropin), &slash(&bus)));
            let out = std::process::Command::new("sh").arg("-c").arg(&script).output().ok()?;
            let looks = std::fs::read_to_string(&polls).unwrap_or_default().lines().count();
            Some((Ok(String::from_utf8_lossy(&out.stdout).into_owned()), std::fs::read_to_string(&calls).unwrap_or_default(), looks))
        };
        let Some((said, restarted, looks)) = run(Some(""), "active") else { return }; // no sh on this PC
        // Empty: one reload and restart; the stand-in hands nothing over, so no pids limit.
        assert_eq!(restarted, "daemon-reload\nrestart user@1000.service\n");
        // The script waits through `activating` for `active` (and its bus) before going on.
        assert!(looks >= 3, "{looks} looks");
        assert_eq!(delegated(&said), Some(vec![]));
        assert_eq!(std::fs::read_to_string(&dropin).unwrap(), "[containers]\npids_limit = 0\n");
        // A restart that leaves the manager failed (S9.23: "Device or resource busy") gets
        // one reset-failed and start, and no more.
        let (_, restarted, _) = run(Some(""), "failed").unwrap();
        assert_eq!(restarted, "daemon-reload\nrestart user@1000.service\nreset-failed user@1000.service\nstart user@1000.service\n");
        // Delegated: no restart, and the drop-in goes so caps work again.
        let (said, restarted, looks) = run(Some("cpu io memory pids"), "active").unwrap();
        assert_eq!((restarted.as_str(), looks), ("", 0), "a session with its controllers is never restarted");
        assert_eq!(delegated(&said).unwrap(), ["cpu", "io", "memory", "pids"]);
        assert!(!dropin.exists());
        // No such file (cgroup v1): nothing restarted, nothing written.
        let (_, restarted, _) = run(None, "active").unwrap();
        assert!(restarted.is_empty() && !dropin.exists());
        assert_eq!(delegated(&Err("ssh: exit 1".into())), None);
        // At start, before the engine: a session restart stops it and engine_up brings it back;
        // the session itself is checked (and repaired once) at every start.
        let source = include_str!("windows.rs");
        let body = &source[source.find("pub async fn ensure_ready").unwrap()..];
        assert!(body.find("delegation_script()").unwrap() < body.find("session_up(&podman)").unwrap());
        assert!(body.find("session_up(&podman)").unwrap() < body.find("engine_up(&podman)").unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Answers the session check with `check` and the restart with `restart`.
    fn session_says(check: &'static str, restart: &'static str) -> Says {
        Box::new(move |_, script: &str| {
            Ok(if script.contains("systemctl kill") {
                restart.into()
            } else if script.starts_with("echo ducky-session:") {
                check.into()
            } else {
                String::new()
            })
        })
    }

    #[tokio::test]
    async fn a_failed_or_busless_session_gets_one_restart_then_the_named_refusal() {
        assert_eq!(session_ok(&Ok("ducky-session: active bus\n".into())), Some(true));
        for down in ["ducky-session: failed nobus", "ducky-session: failed bus", "ducky-session: active nobus"] {
            assert_eq!(session_ok(&Ok(down.into())), Some(false), "{down}");
        }
        for starting in ["ducky-session: activating nobus", "ducky-session: inactive nobus"] {
            assert_eq!(session_ok(&Ok(starting.into())), Some(true), "{starting}: never killed");
        }
        assert_eq!(session_ok(&Ok(String::new())), None);
        assert_eq!(session_ok(&Err("ssh: exit 255".into())), None);
        let restarts = |fake: &Fake| fake.scripts().iter().filter(|(root, s)| *root && s.contains("systemctl kill")).count();
        // Up: nothing restarted.
        let up = Fake::with(vec![Ok("up".into())], session_says("ducky-session: active bus", ""));
        assert_eq!(session_up(&up).await, Ok(false));
        assert_eq!(restarts(&up), 0, "a live session's containers would die");
        // Failed, or active without its bus (State=closing): one restart, which waits for both.
        for check in ["ducky-session: failed nobus", "ducky-session: active nobus"] {
            let fake = Fake::with(vec![Ok("up".into())], session_says(check, "ducky-session: active bus"));
            assert_eq!(session_up(&fake).await, Ok(true), "{check}");
            assert_eq!(restarts(&fake), 1);
        }
        assert!(session_restart().contains("w; echo ducky-session:") && session_restart().contains("= active ] && [ -e /run/user/1000/bus ]"));
        // Still down after the one restart: the named refusal, never conmon's or crun's words.
        let stays = Fake::with(vec![Ok("up".into())], session_says("ducky-session: failed nobus", "ducky-session: failed nobus"));
        assert_eq!(session_up(&stays).await, Err(SESSION_DOWN.to_string()));
        assert_eq!(restarts(&stays), 1, "one repair attempt");
        // engine_up: a silent engine with a failed session, no other distro: the session's answer.
        let alone = Fake { others: vec![], ..Fake::with(vec![Err("cannot connect to Podman".into())], session_says("ducky-session: failed nobus", "ducky-session: failed nobus")) };
        assert_eq!(engine_up(&alone).await, Err(SESSION_DOWN.to_string()));
        assert_eq!(restarts(&alone), 1);
        // Repaired: the engine answers without a hand-started service.
        let repaired = Fake::with(vec![Err("cannot connect to Podman".into()), Ok("up".into())], session_says("ducky-session: failed nobus", "ducky-session: active bus"));
        assert_eq!(engine_up(&repaired).await, Ok(()));
        assert!(!repaired.scripts().iter().any(|(_, s)| s == HAND_START));
        // What a job's Podman says when the session went away under it.
        for said in [
            "Error: conmon exited prematurely",
            "conmon process killed",
            "crun: sd-bus call: Permission denied: OCI permission denied",
            "Failed to connect to user scope bus via local transport",
        ] {
            assert!(session_lost(said), "{said}");
        }
        assert!(!session_lost("Error: no such container") && !session_lost("controller `pids` is not available"));
    }

    #[tokio::test]
    async fn a_silent_socket_gets_one_hand_started_service() {
        let fake = Fake::new(vec![Err("cannot connect to Podman".into()), Ok("up".into())], Ok(String::new()));
        assert_eq!(engine_up(&fake).await, Ok(()));
        let started: Vec<_> = fake.scripts().into_iter().filter(|(root, script)| !root && script.contains("system service")).collect();
        assert_eq!(started.len(), 1);
        assert!(started[0].1.contains("--cgroup-manager=cgroupfs") && started[0].1.contains("--time=0"));
        let fine = Fake::new(vec![Ok("up".into())], Ok(String::new()));
        assert_eq!(engine_up(&fine).await, Ok(()));
        assert!(fine.scripts().is_empty(), "a live socket is left alone");
    }

    #[tokio::test]
    async fn a_busy_session_answers_the_fix_and_terminates_nothing() {
        let busy = "podman info: Error: unable to connect\nuser@1000.service: Failed to spawn executor: Device or resource busy\n";
        let fake = Fake::new(vec![Err(busy.into())], Ok(String::new()));
        let answer = engine_up(&fake).await.unwrap_err();
        assert_eq!(
            answer,
            "The sandbox VM could not start its engine: another Linux distro on this PC holds the session (user@1000.service: Failed to spawn executor: Device or resource busy). Close it with wsl --terminate Ubuntu-24.04, then try again."
        );
        for (_, script) in fake.scripts() {
            assert!(!script.contains("terminate") && !script.contains("shutdown") && !script.contains("wslconfig"), "{script}");
        }
        assert!(!include_str!("windows.rs").contains(&["wsl.exe\", \"--", "terminate"].concat()));
    }

    #[test]
    fn podman_gets_a_private_appdata() {
        let data = data_dir();
        let env = machine_env(&data, Path::new(r"C:\tools\podman\usr\bin"));
        let appdata = env.iter().find(|(k, _)| k == "APPDATA").map(|(_, v)| v.clone()).unwrap();
        assert_eq!(appdata, data.join("appdata").to_string_lossy());
        if let Some(real) = std::env::var_os("APPDATA") {
            assert_ne!(Path::new(&appdata), Path::new(&real));
        }
        let source = include_str!("windows.rs");
        assert!(source[source.find("pub async fn ensure_ready").unwrap()..].contains("\"appdata\"]"), "the folder is made");
    }

    #[test]
    fn container_commands_name_the_machine() {
        let env = vec![("HOME".to_string(), "h".to_string())];
        let named = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            call_env(&env, "uefn-ducky-1a2b3c4d", &args).into_iter().find(|(k, _)| k == "CONTAINER_CONNECTION").map(|(_, v)| v)
        };
        assert_eq!(named(&["info"]).as_deref(), Some("uefn-ducky-1a2b3c4d"));
        assert_eq!(named(&["network", "create", "x"]).as_deref(), Some("uefn-ducky-1a2b3c4d"));
        assert_eq!(named(&["machine", "start", "uefn-ducky-1a2b3c4d"]), None);
        assert_eq!(named(&["machine", "ssh", "uefn-ducky-1a2b3c4d", "true"]), None);
    }

    #[test]
    fn machine_start_never_waits_for_an_answer() {
        assert_eq!(start_args("m"), ["machine", "start", "--update-connection=false", "m"]);
        let source = include_str!("windows.rs");
        let run = &source[source.find("async fn run(&self").unwrap()..];
        let run = &run[..run.find("\n    }\n").unwrap()];
        assert!(run.contains(".stdin(Stdio::null())"));
        assert!(!source.contains(&["self.machine(\"", "start\")"].concat()), "every start goes through start_args");
    }

    #[tokio::test]
    async fn a_failed_session_is_restarted_before_the_hand_start() {
        let says = || session_says("ducky-session: failed nobus", "ducky-session: active bus");
        let fake = Fake::with(vec![Err("down".into()), Ok("up".into())], says());
        assert_eq!(engine_up(&fake).await, Ok(()));
        let scripts: Vec<String> = fake.scripts().into_iter().map(|(root, s)| { assert!(root, "{s}"); s }).collect();
        assert_eq!(scripts, [session_check(), session_restart()], "fixed without a hand start");
        // A restart that doesn't help falls through to the hand start, after it.
        let stuck = Fake::with(vec![Err("down".into())], says());
        assert!(engine_up(&stuck).await.is_err());
        let order: Vec<String> = stuck.scripts().into_iter().map(|(_, s)| s).collect();
        let at = |s: &str| order.iter().position(|x| x == s).unwrap();
        assert!(at(&session_restart()) < at(HAND_START));
    }

    #[test]
    fn the_hand_started_engine_starts_dns_without_a_user_session() {
        // The stand-in is written before the engine starts, and only that engine's PATH has it.
        let (written, started) = (HAND_START.find("> $XDG_RUNTIME_DIR/ducky-bin/systemd-run").unwrap(), HAND_START.find("setsid nohup podman").unwrap());
        assert!(written < started);
        assert!(HAND_START.contains("chmod 755 $XDG_RUNTIME_DIR/ducky-bin/systemd-run; PATH=$XDG_RUNTIME_DIR/ducky-bin:$PATH setsid nohup podman --cgroup-manager=cgroupfs system service"));
        assert_eq!(HAND_START.matches("PATH=").count(), 1, "set for that one command, never exported to the shell");
        // Its three lines: drop the leading options (`-q --scope --user`), run the program itself.
        for line in ["'#!/bin/sh'", r#"'while [ $# -gt 0 ]; do case "$1" in -*) shift ;; *) break ;; esac; done'"#, r#"'exec "$@"'"#] {
            assert!(HAND_START.contains(line), "{line}");
        }
        // One line, and one shell word once quoted for ssh (`Podman::sh`).
        assert!(!HAND_START.contains('\n'));
        let sent = wsl::quote(HAND_START);
        assert!(sent.starts_with('\'') && sent.ends_with('\'') && sent.matches(r"'\''").count() == HAND_START.matches('\'').count());
        // A machine whose own session works never gets it: nothing else writes the stand-in.
        let source = include_str!("windows.rs");
        let code = &source[..source.find("\nmod tests {").unwrap()];
        assert_eq!(code.matches("ducky-bin/systemd-run").count(), 2, "written and made runnable, in HAND_START only");
    }

    #[tokio::test]
    async fn a_live_session_is_never_killed() {
        for state in ["ducky-session: active bus", "ducky-session: inactive nobus", "ducky-session: activating nobus"] {
            let fake = Fake::with(vec![Err("down".into()), Ok("up".into())], session_says(state, "ducky-session: active bus"));
            assert_eq!(engine_up(&fake).await, Ok(()));
            assert!(!fake.scripts().iter().any(|(_, s)| s.contains("systemctl kill")), "{state}");
            assert!(fake.scripts().iter().any(|(_, s)| s == HAND_START));
        }
        let fine = Fake::with(vec![Ok("up".into())], session_says("ducky-session: failed nobus", "ducky-session: active bus"));
        assert_eq!(engine_up(&fine).await, Ok(()));
        assert!(fine.scripts().is_empty(), "a live socket: nothing is asked or killed");
    }

    #[test]
    fn the_update_reaches_only_duckys_machine_and_setup_writes_the_registries_file() {
        let source = include_str!("windows.rs");
        let update = &source[source.find("pub async fn update_wsl").unwrap()..];
        let update = &update[..update.find("\n}\n").unwrap()];
        assert!(update.contains("wsl::update_wsl(click)") && update.contains("existing().await") && update.contains("podman.start_again()"));
        for global in [["--", "shutdown"].concat(), ["--", "terminate"].concat(), [".wsl", "config\")"].concat()] {
            assert!(!update.contains(&global), "{global}");
        }
        assert!(!source.contains(&["write(", "home.join(\".wslconfig"].concat()), ".wslconfig is read only");
        let ready = &source[source.find("pub async fn ensure_ready").unwrap()..];
        assert!(ready.find("names::setup_script()").unwrap() < ready.find("data.join(READY)").unwrap());
    }

    #[tokio::test]
    async fn after_an_update_the_machine_restarts_once_and_only_when_it_ran() {
        let calls = std::cell::Cell::new(0);
        let restart = || async {
            calls.set(calls.get() + 1);
            true
        };
        let done = json!({"ok": true});
        assert_eq!(after_update(done.clone(), true, restart).await["machine_restarted"], true);
        assert_eq!(calls.get(), 1);
        assert_eq!(after_update(done.clone(), false, restart).await["machine_restarted"], false);
        assert_eq!(calls.get(), 1, "a machine that was stopped stays stopped");
        let refused = after_update(json!({"ok": false, "error": "no"}), true, restart).await;
        assert!(refused.get("machine_restarted").is_none());
        assert_eq!(calls.get(), 1, "a failed update leaves the machine as it was");
        assert!(inspected_running(&Ok(r#"[{"Name":"m","State":"running"}]"#.into())));
        assert!(!inspected_running(&Ok(r#"[{"State":"stopped"}]"#.into())) && !inspected_running(&Err("gone".into())));
    }

    #[tokio::test]
    async fn without_wsl_the_answer_is_the_wsl_reason() {
        let state = wsl::state().await;
        let Some(reason) = state.reason() else {
            return; // this PC has WSL; the gate itself is covered in wsl::tests
        };
        let answer = ensure_ready().await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["error"], reason);
        assert_eq!(answer["wsl"], state.label());
    }
}
