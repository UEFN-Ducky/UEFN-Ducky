//! Ducky's Podman machine on Windows (S6.2, S6.2b): one rootless WSL machine kept apart from
//! the person's own Podman (private profile and data folders, S1.3 step 2), named once per
//! install, created with its limits, mounting only the sandboxes folder when that verifies
//! (S1.3 step 6) and with the PC's own addresses rejected inside it (S1.3 step 5).
//! The WSL distro shows as `podman-<name>` in `wsl -l`. The machine is driven only through
//! `podman machine ssh`: running commands in the distro directly dropped Podman's socket. One
//! exception, as root like Podman's own calls: [`keep_on`].

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};

use super::super::walls::policy::PRIVATE_RANGES;
use super::super::{paths, runtimes, wsl};
use super::engine::MachineOptions;

pub const CPUS: u32 = 2;
pub const MEMORY_MB: u32 = 2048;
pub const DISK_GB: u32 = 20;
/// S1.3: the first `init --now` took 150 s.
const INIT_SECONDS: u64 = 600;
/// An `init` downloads Linux first (hundreds of MB, from nothing at each try): it may take this
/// long while its files grow ([`init_run`]).
pub(super) const FIRST_INIT_SECONDS: u64 = 60 * 60;
/// An `init` whose files stay the same this long hangs.
const INIT_STILL: Duration = Duration::from_secs(INIT_SECONDS);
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

tokio::task_local! {
    /// The machine the running work is about ([`at`]).
    static AT: MachineOptions;
}

/// `work` on the machine whose data root is in `options`: everything in this file asks
/// [`data_dir`], and finds that machine's name, profile, notes and lock there. Work outside of
/// this is about the machine all chats share. What `work` spawns does not inherit it: hand the
/// paths over.
pub fn at<F: std::future::Future>(options: MachineOptions, work: F) -> impl std::future::Future<Output = F::Output> {
    AT.scope(options, work)
}

/// [`at`] for a call that doesn't wait.
pub fn at_once<T>(options: MachineOptions, work: impl FnOnce() -> T) -> T {
    AT.sync_scope(options, work)
}

fn options() -> MachineOptions {
    AT.try_with(Clone::clone).unwrap_or_else(|_| MachineOptions::this_ducky())
}

/// One set-up or check of a machine at a time in this process; another machine's never waits.
fn turn() -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static ALL: std::sync::Mutex<std::collections::BTreeMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>> = std::sync::Mutex::new(std::collections::BTreeMap::new());
    std::sync::Arc::clone(ALL.lock().unwrap_or_else(|p| p.into_inner()).entry(data_dir()).or_default())
}

/// The machine's private home, data and temp; outside the sandboxes folder it mounts.
pub fn data_dir() -> PathBuf {
    options().data_dir.join("vm").join("podman")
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
pub fn init_args(name: &str, options: &MachineOptions) -> Vec<String> {
    let mut args: Vec<String> = ["machine", "init", name, "--now"].map(String::from).into();
    for (flag, value) in [("--cpus", CPUS), ("--memory", MEMORY_MB), ("--disk-size", options.disk_gb)] {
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

/// A distro of a sandbox machine of Ducky's, `podman-uefn-ducky-<id>`: the shared one or a
/// chat's own. Not the cluster's.
fn is_sandbox_machine(distro: &str) -> bool {
    distro.strip_prefix("podman-").is_some_and(|name| valid_name(name) && !name.ends_with("-k8s"))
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

const NO_ADDRESSES: &str = "Windows listed none of the PC's own addresses";

/// Load the block and read it back: Ok(the rule count) only when every rule is in the
/// machine. A table with an empty chain is not a block.
async fn block_host(machine: &impl Machine, pc: &[IpAddr]) -> Result<usize, String> {
    let own = dialable(pc).len();
    if own == 0 {
        return Err(NO_ADDRESSES.into());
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

/// [`block_host`] for the addresses Windows listed; without any it is refused, with the reason.
async fn block_listed(machine: &impl Machine, listed: Result<Vec<IpAddr>, String>) -> Result<usize, String> {
    match listed {
        Ok(pc) => block_host(machine, &pc).await,
        Err(why) => Err(format!("{NO_ADDRESSES} ({why})")),
    }
}

/// [`block_host`]; a machine it can't block is stopped (closed, not open): nothing runs in a
/// machine that can dial the PC.
async fn blocked_or_stopped(podman: &Podman) -> Value {
    let host = host_status(block_listed(podman, pc_addresses().await).await);
    if host["host_blocked"] != true {
        let _ = tokio::fs::remove_file(data_dir().join(READY)).await;
        let _ = podman.run(&podman.machine("stop"), 180).await;
    }
    host
}

/// The block again, for a machine an earlier run left running: its rules are only as good as
/// that run's.
pub async fn block_host_again() -> Value {
    let _held = turn().lock_owned().await;
    match existing().await {
        Some(podman) => {
            // The first check by a new version restarts the engine for its new settings, and a
            // machine that can't be closed is stopped: what ran is written down before either.
            note_running(&podman).await;
            let host = blocked_or_stopped(&podman).await;
            if host["host_blocked"] != true {
                return host;
            }
            let host = lan_or_stopped(&podman, host).await;
            if host["host_blocked"] == true {
                settle_note(&podman).await;
            }
            host
        }
        None => host_status(Err("Ducky's Podman machine is not set up yet".into())),
    }
}

/// What ran in the machine before a check or a start that may stop it: `[{id, name, chat,
/// network}]`. Read, and gone, with [`take_stopped`].
const RAN: &str = "ran-before-stop.json";

/// The running containers in a `podman container inspect` answer that a stop must not end for
/// good: a stack's services, the containers made to stay and those of a played pod. Never a
/// single run (started again it would run its command twice), nor a chat's box (its next use
/// starts it). `pods` is `kube_play::pod_owners`: kube play labels nothing, so a pod's
/// container is known by its pod alone, and its network is the one its pod's infra container has.
fn kept_running(inspect: &str, pods: &[(String, String)]) -> Vec<Value> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(inspect.trim()) else { return Vec::new() };
    list.iter()
        .filter(|c| c["State"]["Running"] == true && c["IsInfra"] != true)
        .filter_map(|c| {
            let name = c["Name"].as_str().unwrap_or_default().trim_start_matches('/');
            let labels = &c["Config"]["Labels"];
            if ["com.docker.compose.project", "ducky.container"].iter().any(|label| labels[*label].is_string()) {
                let chat = labels["ducky.chat"].as_str().unwrap_or_default();
                return Some(json!({"id": c["Id"], "name": name, "chat": chat, "network": c["HostConfig"]["NetworkMode"]}));
            }
            c["Pod"].as_str().filter(|pod| !pod.is_empty())?;
            let (_, chat) = pods.iter().find(|(pod, _)| name.strip_prefix(pod.as_str()).is_some_and(|rest| rest.starts_with('-')))?;
            let infra = c["HostConfig"]["NetworkMode"].as_str().and_then(|mode| mode.strip_prefix("container:"));
            // Not found: no network, so it is named and never started by itself.
            let network = list.iter().find(|other| infra.is_some() && other["Id"].as_str() == infra).map(|other| other["HostConfig"]["NetworkMode"].clone());
            Some(json!({"id": c["Id"], "name": name, "chat": chat, "network": network}))
        })
        .collect()
}

/// How long ago a container may have ended to be named by [`down_now`].
const ENDED_LATELY: u64 = 600;

/// The containers made to stay (as in [`kept_running`]) that ended lately, by the names a
/// person gave, from `podman ps -a --pod --format json`.
fn ended_lately(ps: &str, now: u64) -> Vec<String> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(ps.trim()) else { return Vec::new() };
    list.iter()
        .filter(|c| c["State"] == "exited" && c["IsInfra"] != true)
        .filter(|c| c["ExitedAt"].as_u64().is_some_and(|at| now.saturating_sub(at) < ENDED_LATELY))
        .filter_map(|c| {
            let label = |key: &str| c["Labels"][key].as_str().filter(|value| !value.is_empty());
            if let Some(own) = label("ducky.container") {
                return Some(own.to_string());
            }
            if let Some(project) = label("com.docker.compose.project") {
                // `ducky-<chat's mark>-shop`, as `stacks` names a chat's project.
                let stack = project.strip_prefix("ducky-").and_then(|rest| rest.split_once('-')).map_or(project, |(_, stack)| stack);
                return Some(format!("{stack}/{}", label("com.docker.compose.service").unwrap_or_default()));
            }
            c["PodName"].as_str().filter(|pod| !pod.is_empty())?;
            let name = c["Names"][0].as_str()?;
            // `ducky-<the chat's first 8 letters>-shop-cache`, as `kube_check::prefix` names it.
            let own = name.strip_prefix("ducky-").and_then(|rest| rest.get(8..)?.strip_prefix('-')).filter(|own| !own.is_empty());
            Some(own.unwrap_or(name).to_string())
        })
        .collect()
}

/// For the answer of the person's start of the VM: what is not running although it was lately.
/// The machine can go down with no check or start of this Ducky's: Windows ends it seconds after
/// a Ducky that held it is gone (seen live with 1.2.554: 11 to 21 s), so an update takes the
/// person's containers down and no note of [`note_running`] tells of it. They are named, not
/// started: which project starts with Ducky is the person's setting.
pub async fn down_now() -> Option<Value> {
    let ps = podman_cmd(&["ps", "-a", "--pod", "--format", "json"]).await.ok()?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    let down = ended_lately(&ps, now);
    let note = format!("Not running now: {}. They ended in the last 10 minutes, with the sandbox VM or before it. Start them when you need them.", down.join(", "));
    (!down.is_empty()).then(|| json!({"started_again": [], "still_stopped": down, "note": note}))
}

async fn running(podman: &Podman) -> Result<Vec<Value>, String> {
    let ids = podman.run(&["ps", "--quiet", "--no-trunc"].map(String::from), 60).await?;
    let ids: Vec<String> = ids.split_whitespace().map(String::from).collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let pods = super::kube_play::pod_owners(&super::kube_play::runtime_dir());
    Ok(kept_running(&podman.run(&["container".to_string(), "inspect".to_string()].into_iter().chain(ids).collect::<Vec<_>>(), 60).await?, &pods))
}

/// [`RAN`] in `data` with `more`: an earlier note nobody read yet stays.
#[allow(clippy::disallowed_methods)] // one small file, before a stop
fn note_in(data: &Path, more: Vec<Value>) {
    let mut all = read_note(data);
    all.extend(more.into_iter().filter(|c| !all.iter().any(|had| had["id"] == c["id"])).collect::<Vec<_>>());
    let _ = if all.is_empty() { std::fs::remove_file(data.join(RAN)) } else { std::fs::write(data.join(RAN), Value::Array(all).to_string()) };
}

#[allow(clippy::disallowed_methods)] // one small file
fn read_note(data: &Path) -> Vec<Value> {
    std::fs::read_to_string(data.join(RAN)).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
}

async fn note_running(podman: &Podman) {
    if let Ok(now) = running(podman).await {
        note_in(&data_dir(), now);
    }
}

/// The machine stayed up: only what no longer runs stays noted. Unread, all of it stays: a
/// start of a container that runs changes nothing.
async fn settle_note(podman: &Podman) {
    if read_note(&data_dir()).is_empty() {
        return;
    }
    if let Ok(now) = running(podman).await {
        let gone = still_gone(take_stopped(), &now);
        note_in(&data_dir(), gone);
    }
}

fn still_gone(noted: Vec<Value>, now: &[Value]) -> Vec<Value> {
    noted.into_iter().filter(|c| !now.iter().any(|up| up["id"] == c["id"])).collect()
}

/// The containers a check or a start took down with the machine; asked once.
pub fn take_stopped() -> Vec<Value> {
    let noted = read_note(&data_dir());
    if !noted.is_empty() {
        forget_stopped();
    }
    noted
}

/// A stop that was meant (the person's, the idle one): nothing comes back by itself.
#[allow(clippy::disallowed_methods)] // one small file
pub fn forget_stopped() {
    let _ = std::fs::remove_file(data_dir().join(RAN));
}

/// Starts `stopped` again and says what came back. `may` is the project's network rule. A
/// container on a network the home-network rules don't hold (Podman's old default, `pasta`) is
/// not started by itself: it would reach the home network. A service that needs another one gets
/// a second try after it.
pub fn start_again(stopped: &[Value], may: &dyn Fn(&str, &str) -> Result<(), String>, start: &dyn Fn(&str) -> Result<(), String>) -> Value {
    let (mut again, mut left): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let mut waiting: Vec<&Value> = stopped.iter().collect();
    for last in [false, true] {
        for one in std::mem::take(&mut waiting) {
            let said = |key: &str| one[key].as_str().unwrap_or_default();
            let ruled = if !["bridge", "none"].contains(&said("network")) {
                Err("it was made before containers were kept off the home network. Make it again".to_string())
            } else if said("chat").is_empty() {
                Ok(())
            } else {
                may(said("chat"), said("name"))
            };
            match ruled.and_then(|()| start(said("id"))) {
                Ok(()) => again.push(said("name").to_string()),
                Err(why) if last => left.push(format!("{} ({})", said("name"), why.trim().trim_end_matches('.'))),
                Err(_) => waiting.push(one),
            }
        }
    }
    let mut note = String::from("Containers stopped while Ducky set the sandbox VM up again.");
    if !again.is_empty() {
        note += &format!(" Started again: {}.", again.join(", "));
    }
    if !left.is_empty() {
        note += &format!(" Still stopped: {}.", left.join(", "));
    }
    json!({"started_again": again, "still_stopped": left, "note": note})
}

/// Podman beside its own socket, in the machine: the user's, else the one it names itself.
const DIAL: &str = r#"s=/run/user/$(id -u)/podman/podman.sock; [ -S "$s" ] || s=$(podman info --format '{{.Host.RemoteSocket.Path}}'); exec podman --url "unix://${s#unix://}" system dial-stdio"#;

/// `dial-stdio` runs in the machine: this PC's client (6.2.1) opens that one connection without
/// the machine's key, so it never gets in.
fn dial_args(name: &str) -> Vec<String> {
    vec!["machine".into(), "ssh".into(), name.into(), "sh".into(), "-c".into(), wsl::quote(DIAL)]
}

/// A program whose stdin and stdout are Podman's API in the machine. For when the machine's
/// Windows pipe is not there (a helper beside the machine, win-sshproxy, serves it, and it can be
/// gone while the machine runs), and for the engine's door: a pipe can't pass on an end of input.
// ponytail: one ssh login per connection; keep one open and share it if tools feel slow.
pub async fn api_stdio() -> Result<tokio::process::Child, String> {
    let podman = existing().await.ok_or("Ducky's Podman machine is not set up yet.")?;
    let args = dial_args(&podman.name);
    let mut command = tokio::process::Command::new(&podman.exe);
    super::engine::no_window(command.as_std_mut());
    command.args(&args).envs(call_env(&podman.env, &podman.name, &args)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    command.spawn().map_err(|error| format!("podman system dial-stdio: {error}"))
}

/// How long Windows is asked for the PC's addresses: one ask, and all of them with their pauses.
/// A refusal still has to stop the machine within `engine::START_LIMIT`.
const ONE_ASK: Duration = Duration::from_secs(30);
const ALL_ASKS: Duration = Duration::from_secs(45);

/// The PC's own addresses (every adapter, the WSL one included), or why Windows named none.
async fn pc_addresses() -> Result<Vec<IpAddr>, String> {
    asked_again(ask_windows_addresses, Duration::from_secs(2), ONE_ASK, ALL_ASKS).await
}

/// `ask` until it names an address a container could dial, three times at most and within `all`.
/// On a busy PC the command below can come back empty, and one empty list refused the VM (GitHub,
/// Dec 28 2026). Never Ok without such an address: Err says what went wrong.
async fn asked_again<A: std::future::Future<Output = Result<Vec<IpAddr>, String>>>(ask: impl Fn() -> A, pause: Duration, one: Duration, all: Duration) -> Result<Vec<IpAddr>, String> {
    let until = tokio::time::Instant::now() + all;
    let left = || until.saturating_duration_since(tokio::time::Instant::now());
    let (mut asked, mut why) = (0, String::new());
    while asked < 3 && !left().is_zero() {
        if asked > 0 {
            tokio::time::sleep(pause.min(left())).await;
        }
        let limit = one.min(left());
        if limit.is_zero() {
            break;
        }
        asked += 1;
        why = match tokio::time::timeout(limit, ask()).await {
            Ok(Ok(found)) if !dialable(&found).is_empty() => return Ok(found),
            Ok(Ok(found)) if found.is_empty() => "PowerShell answered with an empty list".into(),
            Ok(Ok(_)) => "PowerShell listed only addresses like 127.0.0.1".into(),
            Ok(Err(error)) => error,
            // Cut short by `all`: an earlier ask's reason says more.
            Err(_) if limit < one && !why.is_empty() => why,
            Err(_) => format!("PowerShell took longer than {} s", limit.as_secs()),
        };
    }
    let times = match asked {
        1 => "asked once".to_string(),
        2 => "asked twice".to_string(),
        n => format!("asked {n} times"),
    };
    Err(format!("{why}, {times}"))
}

/// The addresses PowerShell printed, or its error when none of them can be dialed.
fn listed_addresses(code: Option<i32>, stdout: &str, stderr: &str) -> Result<Vec<IpAddr>, String> {
    // ponytail: `%zone` suffixes (link-local v6) don't parse and are skipped; containers can't route to them anyway
    let found: Vec<IpAddr> = stdout.lines().filter_map(|line| line.trim().parse().ok()).collect();
    if !dialable(&found).is_empty() {
        return Ok(found);
    }
    match stderr.lines().map(str::trim).find(|line| !line.is_empty() && !line.starts_with("#<")) {
        Some(line) => Err(format!("PowerShell ended with an error: {}", without_addresses(line).chars().take(200).collect::<String>())),
        None if code != Some(0) => Err(code.map_or("PowerShell was ended".into(), |code| format!("PowerShell ended with exit code {code}"))),
        None => Ok(found),
    }
}

/// `line` with each IP address in it left out: the refusal is shown and logged.
fn without_addresses(line: &str) -> String {
    let part = |c: char| c.is_ascii_hexdigit() || matches!(c, '.' | ':' | '%');
    let mut out = String::new();
    let mut rest = line;
    while let Some(first) = rest.chars().next() {
        let end = rest.find(|c| part(c) != part(first)).unwrap_or(rest.len());
        let (piece, after) = rest.split_at(end);
        let bare = piece.trim_matches(['.', ':']).split('%').next().unwrap_or_default();
        let address = part(first) && (bare.parse::<IpAddr>().is_ok() || piece.trim_end_matches('.').split('%').next().unwrap_or_default().parse::<IpAddr>().is_ok());
        out.push_str(if address { "(an address)" } else { piece });
        rest = after;
    }
    out
}

async fn ask_windows_addresses() -> Result<Vec<IpAddr>, String> {
    let mut command = tokio::process::Command::new(system32().join("WindowsPowerShell").join("v1.0").join("powershell.exe"));
    super::engine::no_window(command.as_std_mut());
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", "(Get-NetIPAddress).IPAddress"])
        // Its own modules, not PowerShell 7's, when Ducky was started from there.
        .env_remove("PSModulePath")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // [`asked_again`] drops an ask that takes too long: its PowerShell ends with it.
        .kill_on_drop(true);
    let out = command.output().await.map_err(|error| format!("PowerShell did not start: {error}"))?;
    listed_addresses(out.status.code(), &String::from_utf8_lossy(&out.stdout), &String::from_utf8_lossy(&out.stderr))
}

struct Podman {
    exe: PathBuf,
    env: Vec<(String, String)>,
    name: String,
}

impl Podman {
    /// Runs podman; Ok(stdout) on success, else Err(what it said, its error first).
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
                Err(format!("podman {shown}: {}", super::said::or_exit_code(super::said::telling(&said, 600), "it", out.status.code())))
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
        started(self.run(&start_args(&self.name), INIT_SECONDS).await, || keep_on(&self.name)).await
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

/// What `podman machine start` runs in the distro, and the file that marks a machine made by
/// Podman 6.1 or older (6.2.1: `StartVM` in `wsl/stubber.go`, `bootstrap` and `legacyEnterns` in
/// `wsl/declares.go`).
const BOOTSTRAP: &str = "/root/bootstrap";
const LEGACY: &str = "/usr/local/bin/enterns";

/// Root script: a distro that runs stays on. Windows ends one about 15 s after the last `wsl.exe`
/// in it is gone, whatever systemd and ssh still run there, unless a process such a call left
/// behind lives (measured with WSL 3.0.5: off after 16 s, with a `sleep 90` after 106 s). Podman's
/// start leaves a root `sleep infinity` for that. A distro another program booted has none, and
/// Podman calls it "already running" and does nothing. So its bootstrap is run here, once: no
/// restart, nothing in the machine ends, and a stop ends it as always. An older machine only
/// counts as running with the systemd its bootstrap left behind, which keeps it on.
///
/// Other `sleep infinity`s hold nothing: a box's and [`lan_holder`]'s are the user's, one in a
/// pod of the cluster machine is root's with process ids of its own, and one that came over ssh
/// is in one of systemd's slices.
fn keep_on_script(bootstrap: &str, legacy: &str, proc: &str) -> String {
    format!(
        "[ -e {legacy} ] && exit 0\n\
         for p in $(ps -e -o pid= -o uid= -o args= | awk '$2 == 0 && $3 == \"sleep\" && $4 == \"infinity\" {{print $1}}'); do\n\
         [ \"$(readlink {proc}/$p/ns/pid)\" = \"$(readlink {proc}/1/ns/pid)\" ] && ! grep -q '[.]slice' {proc}/$p/cgroup && exit 0\n\
         done\n\
         {bootstrap} </dev/null && echo ducky-kept-on\n"
    )
}

/// [`keep_on_script`] in the distro of `machine`. Not over ssh: what sshd starts doesn't count for
/// Windows. The script goes in on stdin, as Podman's own do: wsl.exe rewrites arguments.
pub async fn keep_on(machine: &str) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut command = tokio::process::Command::new(wsl::wsl_exe());
    super::engine::no_window(command.as_std_mut());
    command.args(["--distribution", &format!("podman-{machine}"), "--user", "root", "sh"]).env("WSL_UTF8", "1");
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let run = async {
        let mut child = command.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(keep_on_script(BOOTSTRAP, LEGACY, "/proc").as_bytes()).await?;
        }
        child.wait_with_output().await
    };
    let failed = |why: String| format!("the Linux VM ran already and could not be kept on: {why}");
    // The bootstrap waits up to 60 s for systemd.
    let out = tokio::time::timeout(Duration::from_secs(120), run).await.map_err(|_| failed("no answer within 120 s".into()))?.map_err(|error| failed(error.to_string()))?;
    if !out.status.success() {
        return Err(failed(super::said::or_exit_code(super::said::telling(&String::from_utf8_lossy(&out.stderr), 600), "it", out.status.code())));
    }
    if String::from_utf8_lossy(&out.stdout).contains("ducky-kept-on") {
        eprintln!("sandbox_vm: pid {} {machine} was started by something else and is kept on now", std::process::id());
    }
    Ok(())
}

/// The end of a `machine start`: one that runs already was maybe started by another program, so
/// it is kept on. Podman's own start did that itself.
pub async fn started<F: std::future::Future<Output = Result<(), String>>>(said: Result<String, String>, keep_on: impl FnOnce() -> F) -> Result<(), String> {
    match said {
        Ok(_) => Ok(()),
        Err(error) if error.contains("already running") => keep_on().await,
        Err(error) => Err(error),
    }
}

/// `init`, a `machine init` whose Podman keeps its files in `data`: a slow connection gets its time,
/// one that got no further for [`INIT_STILL`] is ended.
pub(super) async fn init_run(init: impl std::future::Future<Output = Result<String, String>>, data: &Path) -> Result<String, String> {
    let data = data.to_path_buf();
    let size = move || paths::dir_size(&data, 100_000);
    let ran = while_it_moves(init, size, Duration::from_secs(5), INIT_STILL).await;
    ran.unwrap_or_else(|| Err(format!("podman machine init got no further for {} minutes", INIT_STILL.as_secs() / 60)))
}

/// What `work` answers; None when `size`, read every `look`, stayed the same for `still`.
async fn while_it_moves<T>(work: impl std::future::Future<Output = T>, size: impl Fn() -> u64 + Clone + Send + 'static, look: Duration, still: Duration) -> Option<T> {
    let mut work = std::pin::pin!(work);
    let (mut last, mut moved) = (0, std::time::Instant::now());
    loop {
        if let Ok(done) = tokio::time::timeout(look, &mut work).await {
            return Some(done);
        }
        let now = tokio::task::spawn_blocking(size.clone()).await.unwrap_or(last);
        if now != last {
            (last, moved) = (now, std::time::Instant::now());
        }
        if moved.elapsed() >= still {
            return None;
        }
    }
}

/// The end of a `machine init --now`: its machine can be made and its first start still fail
/// (the ssh port `init` chose was taken by the time sshd wanted it). A start chooses a free port,
/// so a machine that is there gets one more. `again` stops it first: one half up answers a
/// start with "already running".
pub async fn up_after_init(
    init: Result<String, String>,
    there: impl std::future::Future<Output = bool>,
    again: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let Err(error) = init else { return Ok(()) };
    if !there.await {
        return Err(error);
    }
    again.await.map_err(|second| format!("{second} (its first start: {error})"))
}

/// What a `podman machine inspect` answer says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Inspected {
    Running,
    /// Made, and not running.
    Made,
    Missing,
    /// No answer, a late or a cut-off one: never a reason to make the machine, which would stop
    /// the one that is there.
    Unread,
}

/// `was_made`: Ducky's marker says the machine was set up once, so only Podman's clear word
/// that it does not exist counts as missing.
fn inspected(said: &Result<String, String>, was_made: bool) -> Inspected {
    match said {
        Ok(text) => match serde_json::from_str::<Value>(text.trim()) {
            Ok(list) if list[0]["State"].as_str().is_some_and(|state| state.eq_ignore_ascii_case("running")) => Inspected::Running,
            Ok(list) if list[0].is_object() => Inspected::Made,
            _ => Inspected::Unread,
        },
        Err(error) if error.contains("does not exist") => Inspected::Missing,
        Err(error) if was_made || error.contains("took longer than") => Inspected::Unread,
        Err(_) => Inspected::Missing,
    }
}

/// [`inspected`] now; an unread answer is asked again twice, a few seconds later.
async fn inspect(podman: &Podman) -> Inspected {
    for _ in 0..2 {
        match inspected(&podman.run(&podman.machine("inspect"), 60).await, machine_exists()) {
            Inspected::Unread => tokio::time::sleep(Duration::from_secs(3)).await,
            read => return read,
        }
    }
    inspected(&podman.run(&podman.machine("inspect"), 60).await, machine_exists())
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
/// Beside another sandbox machine that runs there is no restart: all distros share one
/// control-group tree, whose place for this session the other one holds, so it can't come up
/// ([`HAND_START`] does without it).
async fn session_up(machine: &impl Machine) -> Result<bool, String> {
    if session_ok(&machine.sh(true, &session_check()).await) != Some(false) {
        return Ok(false);
    }
    if beside_another(machine).await {
        return Err(SESSION_DOWN.into());
    }
    match session_ok(&machine.sh(true, &session_restart()).await) {
        Some(false) => Err(SESSION_DOWN.into()),
        _ => Ok(true),
    }
}

/// Another sandbox machine of Ducky's runs now.
async fn beside_another(machine: &impl Machine) -> bool {
    machine.others().await.iter().any(|distro| is_sandbox_machine(distro))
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
    delegation_script_at(SUBTREE, NO_PIDS_DROPIN, SESSION_BUS)
}

const SUBTREE: &str = "/sys/fs/cgroup/user.slice/user-1000.slice/cgroup.subtree_control";

/// [`delegation_script`] beside another sandbox machine that runs: only the drop-in for what the
/// session has now. A restart of the session would find its place in the shared control-group
/// tree taken ([`session_up`]), and one that ran would be lost.
pub fn delegation_look() -> String {
    format!("f={SUBTREE}; d={NO_PIDS_DROPIN}; {}", delegation_dropin())
}

/// Writes or drops the drop-in `$d` for what `$f` lists, and prints it.
fn delegation_dropin() -> &'static str {
    "if [ ! -f $f ] || grep -qw pids $f 2>/dev/null; then rm -f $d; \
     else mkdir -p \"$(dirname $d)\" && printf '[containers]\\npids_limit = 0\\n' > $d; fi; \
     echo ducky-delegated: $(cat $f 2>/dev/null)"
}

/// [`delegation_script`] on the given files (a test runs it on its own).
fn delegation_script_at(subtree: &str, dropin: &str, bus: &str) -> String {
    format!(
        "f={subtree}; d={dropin}; {wait}; \
         has() {{ for c in $1; do grep -qw $c $f 2>/dev/null || return 1; done; }}; \
         if [ -f $f ] && ! has 'pids memory cpu'; then systemctl daemon-reload; systemctl restart user@1000.service; w; \
         [ \"$(systemctl is-active user@1000.service)\" = active ] || {{ systemctl reset-failed user@1000.service; systemctl start user@1000.service; w; }}; fi; {dropin_for}",
        wait = session_wait(bus),
        dropin_for = delegation_dropin()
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
    dropin_script(NO_FIREWALL_DROPIN, "[network]\nfirewall_driver=\"none\"\n")
}

fn dropin_script(file: &str, body: &str) -> String {
    format!(
        "mkdir -p /etc/containers/containers.conf.d; if [ \"$(cat {file} 2>/dev/null)\" = \"$(printf '%s' '{}')\" ]; then echo ducky-dropin-kept; else printf '%s' '{}' > {file} && echo ducky-dropin-new; fi",
        body.trim_end(),
        body
    )
}

pub const BRIDGE_DROPIN: &str = "/etc/containers/containers.conf.d/50-ducky-bridge.conf";

/// Root script: a container that names no network joins Podman's default bridge, so it passes
/// [`lan_script`]'s rules. Rootless Podman's own default (pasta) gives it a namespace of its
/// own, with no rule in it: it reached the home network (tried live, Podman 6.2.1). Not for a
/// build's RUN steps: only `podman build --isolation oci` inside the machine puts them there.
///
/// A container's log goes into a file of its own. Podman's default is the machine's journal, which
/// all containers share: past 10,000 lines in 30 s it drops lines, of the quiet containers too (seen
/// live: 3 of 30 lines kept beside a container that wrote 200 MB, and 27 MB of those). At 100 MB,
/// `stack_check`'s own limit, a file starts over. A container made before keeps the journal.
pub fn bridge_default_script() -> String {
    dropin_script(BRIDGE_DROPIN, "[containers]\nnetns=\"bridge\"\nlog_driver=\"k8s-file\"\nlog_size_max=104857600\n")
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
/// namespace. Traffic inside one bridge is switched, but still comes through this chain
/// (`bridge-nf-call-iptables` is 1 in WSL, seen live), so each bridge to itself passes first:
/// by name, since nft can't compare the two. Podman names its bridges `podman0`, `podman1`, …
/// and takes the lowest free one. Prints `ducky-bridges-isolated` when in place.
// ponytail: 256 networks at once; a bridge past that can't talk to itself.
pub const BETWEEN_BRIDGES_SCRIPT: &str = r#"podman unshare --rootless-netns sh -c 'same=$(i=0; while [ $i -lt 256 ]; do printf "\"podman%s\" . \"podman%s\", " $i $i; i=$((i+1)); done); printf "%s\n" "table inet ducky_bridges" "delete table inet ducky_bridges" "table inet ducky_bridges {" "chain ducky_fwd {" "type filter hook forward priority -10; policy accept;" "iifname . oifname { $same } accept" "iifname \"podman*\" oifname \"podman*\" drop" "}" "}" | nft -f - && echo ducky-bridges-isolated'"#;

/// Root script: what [`lan_script`]'s rules need in the kernel; a rootless user can't load it.
/// Built in or absent, it says nothing: rules that don't load are seen when they are read back.
pub const LAN_MODULES_SCRIPT: &str = "for m in nft_ct nft_reject_inet; do modprobe $m 2>/dev/null; done; true";

/// Run inside the rootless network namespace: load the table, write what is loaded to
/// `ducky-lan` in the user's runtime folder, then stay (see [`lan_script`]).
fn lan_holder() -> String {
    let rejects: Vec<String> = PRIVATE_RANGES.iter().map(|range| format!("'{} daddr {range} reject'", if range.contains(':') { "ip6" } else { "ip" })).collect();
    [
        "f=$XDG_RUNTIME_DIR/ducky-lan; ns=$(awk '/^nameserver/ {print $2}' /etc/resolv.conf); ",
        // Answers to a published port, IPv6 neighbour discovery, and what goes to a bridge:
        // between two bridges Podman's isolation or BETWEEN_BRIDGES_SCRIPT decides, in its own table.
        "rules() { printf '%s\\n' 'ct state established,related accept' 'icmpv6 type { 135, 136 } accept' 'oifname \"podman*\" accept'; ",
        "for a in $ns; do case $a in *[!0-9a-fA-F:.]*) ;; \
         *:*) echo \"ip6 daddr $a meta l4proto { tcp, udp } th dport 53 accept\" ;; \
         *) echo \"ip daddr $a meta l4proto { tcp, udp } th dport 53 accept\" ;; esac; done; ",
        "printf '%s\\n' ",
        rejects.join(" ").as_str(),
        "; }; ",
        "{ { printf '%s\\n' 'table inet ducky_lan' 'delete table inet ducky_lan' 'table inet ducky_lan {' 'chain ducky_lan_out {' 'type filter hook forward priority -5; policy accept;'; rules; printf '%s\\n' '}' '}'; } | nft -f - ",
        "&& nft list table inet ducky_lan | sed -n 's/.*daddr \\([^ ]*\\) reject.*/ducky-lan:\\1/p'; } > $f.part 2>&1; ",
        "echo $$ > $f.pid; mv $f.part $f; exec sleep infinity",
    ]
    .concat()
}

/// User script: containers on Podman's bridges can't reach the home network ([`PRIVATE_RANGES`]).
/// The rules live in the rootless network namespace, never in the machine's own: every WSL
/// distro shares that one, so the person's Ubuntu and Docker Desktop would lose their home and
/// company network with it. Pulls run outside the namespace and keep both.
///
/// Podman deletes that namespace, rules and all, when its last user leaves (`rootlessnetns`'
/// ref count; a `podman unshare --rootless-netns` counts while it runs), and at a start no
/// container is there yet. So the shell that loaded the rules stays as a `sleep`: it holds the
/// namespace for as long as the machine runs. The new holder is in before the old one goes.
/// Prints `ducky-lan:<range>` for each reject that is loaded, else what went wrong.
pub fn lan_script() -> String {
    format!(
        "export XDG_RUNTIME_DIR=/run/user/$(id -u); f=$XDG_RUNTIME_DIR/ducky-lan; old=$(cat $f.pid 2>/dev/null); rm -f $f; \
         setsid nohup podman unshare --rootless-netns sh -c {} > $f.log 2>&1 < /dev/null & \
         i=0; while [ ! -e $f ] && [ $i -lt 60 ]; do sleep 0.5; i=$((i+1)); done; \
         [ -n \"$old\" ] && [ \"$(cat /proc/$old/comm 2>/dev/null)\" = sleep ] && kill $old; \
         cat $f 2>/dev/null || tail -n 5 $f.log; true",
        wsl::quote(&lan_holder())
    )
}

/// What [`lan_script`] printed: Ok only when every range was read back.
pub fn lan_closed(said: &str) -> Result<(), String> {
    let loaded: Vec<&str> = said.lines().filter_map(|line| line.trim().strip_prefix("ducky-lan:")).collect();
    let missing: Vec<&str> = PRIVATE_RANGES.iter().copied().filter(|range| !loaded.contains(range)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let why: Vec<&str> = said.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with("ducky-lan:")).collect();
    let why = if why.is_empty() { String::new() } else { format!(" ({})", why.join(" ")) };
    Err(format!("no rule for {}{why}", missing.join(", ")))
}

/// `host` (a block that holds) with the home network's answer: open, the machine is not blocked.
pub fn with_lan(mut host: Value, lan: Result<(), String>) -> Value {
    match lan {
        Ok(()) => host["host_block"] = json!(format!("{}; the PC and the home network are rejected for running containers", host["host_block"].as_str().unwrap_or_default())),
        Err(error) => {
            host["host_blocked"] = json!(false);
            host["host_block"] = json!(format!("the home network is not closed to containers: {error}"));
        }
    }
    host
}

/// For a kind node (`podman exec -i <node> nft -f -`), after each start of it: a cluster's pods
/// can't reach the home network. A rootful cluster's bridge sits in the namespace every WSL
/// distro shares, so the rules go into the node's own, and no distro of the person's is in one.
/// `node_net` is the subnet of the cluster's own network (its nodes and its DNS), which passes
/// with kind's pod and service ranges. The output chain is for pods on the node's network
/// (`hostNetwork`), which the forward chain does not see.
pub fn node_lan_rules(node_net: &str) -> String {
    let family = |range: &str| if range.contains(':') { "ip6" } else { "ip" };
    let mut rules = String::from("ct state established,related accept\nicmpv6 type { 135, 136 } accept\n");
    for range in [node_net, KIND_PODS, KIND_SERVICES] {
        rules += &format!("{} daddr {range} accept\n", family(range));
    }
    for range in PRIVATE_RANGES {
        rules += &format!("{} daddr {range} reject\n", family(range));
    }
    format!(
        "table inet ducky_lan\ndelete table inet ducky_lan\ntable inet ducky_lan {{\n\
         chain ducky_lan_pods {{\ntype filter hook forward priority -5; policy accept;\n{rules}}}\n\
         chain ducky_lan_node {{\ntype filter hook output priority -5; policy accept;\noifname \"lo\" accept\n{rules}}}\n}}\n"
    )
}

/// kind's own ranges for pods and services (`networking` in its config leaves them out).
const KIND_PODS: &str = "10.244.0.0/16";
const KIND_SERVICES: &str = "10.96.0.0/16";

/// What `podman exec <node> nft list table inet ducky_lan` answered: Ok only when every range
/// is rejected in both chains of [`node_lan_rules`].
pub fn node_lan_closed(listed: &str) -> Result<(), String> {
    let missing: Vec<&str> = PRIVATE_RANGES.iter().copied().filter(|range| listed.matches(&format!("daddr {range} reject")).count() < 2).collect();
    if missing.is_empty() { Ok(()) } else { Err(format!("no rule for {} in the cluster's node", missing.join(", "))) }
}

async fn block_lan(machine: &impl Machine) -> Result<(), String> {
    let _ = machine.sh(true, LAN_MODULES_SCRIPT).await;
    if machine.sh(true, &bridge_default_script()).await?.contains("ducky-dropin-new") {
        // The engine reads its settings when it starts.
        let _ = machine.sh(false, STOP_ENGINE).await;
        engine_up(machine).await?;
    }
    lan_closed(&machine.sh(false, &lan_script()).await?)
}

/// [`block_lan`] on a machine whose host block holds; one it can't close is stopped, as in
/// [`blocked_or_stopped`].
async fn lan_or_stopped(podman: &Podman, host: Value) -> Value {
    let host = with_lan(host, block_lan(podman).await);
    if host["host_blocked"] != true {
        let _ = tokio::fs::remove_file(data_dir().join(READY)).await;
        let _ = podman.run(&podman.machine("stop"), 180).await;
    }
    host
}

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

/// The engine client this start uses, with its version: the one the machine runs on
/// (`upgrade`'s record) until `upgrade::switch` moved it, else the pinned one. A start with a
/// pin that waits or failed would be the switch without its checks.
#[allow(clippy::disallowed_methods)] // a stat and a small file, once per start
fn client_bin(pinned: PathBuf, record: Option<super::upgrade::Record>) -> (PathBuf, String) {
    match record.map(|record| (record.current.dir.join("usr").join("bin"), record.current.version)) {
        Some((bin, version)) if bin.join("podman.exe").is_file() => (bin, version),
        _ => (pinned, wsl::PODMAN_VERSION.into()),
    }
}

/// S6.2: Podman's zip, then Ducky's machine (created once, started when stopped), drives
/// hidden once, bridge modules loaded and host addresses rejected every time, the engine
/// checked (hand-started once when another distro holds the session). Answers like
/// `runtimes::setup` plus `drives_hidden`, `host_blocked`, `bridges_ready`; without WSL 2 it
/// answers S8.5's reason and tries nothing. A machine whose host block is not in place is
/// stopped and the answer is not ok. Only Ducky's own machine is touched.
pub async fn ensure_ready() -> Value {
    let _held = turn().lock_owned().await;
    let wsl_state = wsl::state().await;
    // It may ask Windows why (a PowerShell call): off this thread.
    let gate = tokio::task::spawn_blocking(move || wsl::gate(wsl_state)).await.unwrap_or_else(|error| Err(error.to_string()));
    if let Err(reason) = gate {
        return json!({"ok": false, "runtime": "podman", "error": reason, "wsl": wsl_state.label()});
    }
    if let Some(reason) = missing_tool(&system32()) {
        return json!({"ok": false, "runtime": "podman", "error": reason});
    }
    let zip = runtimes::setup_pinned("podman").await;
    if zip["ok"] != true {
        return zip;
    }
    let pinned = Path::new(zip["path"].as_str().unwrap_or_default()).join("usr").join("bin");
    let record = super::upgrade::read_record(&super::upgrade::record_path(&options().data_dir));
    let (bin, version) = client_bin(pinned, record);
    // Before the machine starts: Windows keeps a running program's file as it is.
    let programs = bin.clone();
    let _ = tokio::task::spawn_blocking(move || crate::sandbox::label::tools_in(&programs)).await;
    let data = data_dir();
    for sub in ["home", "data", "temp", "appdata"] {
        let _ = tokio::fs::create_dir_all(data.join(sub)).await;
    }
    let at = data.clone();
    let name = tokio::task::spawn_blocking(move || machine_name(&at)).await.unwrap_or_default();
    let podman = Podman { exe: bin.join("podman.exe"), env: machine_env(&data, &bin), name };
    let seen = inspect(&podman).await;
    if seen == Inspected::Unread {
        return json!({"ok": false, "runtime": "podman", "error": super::engine::NOT_ANSWERING});
    }
    let made = seen != Inspected::Missing;
    if seen == Inspected::Running {
        // It runs already, with whatever a step below may take down.
        note_running(&podman).await;
    }
    let hiding = (!made).then(|| super::start_menu::watch(&format!("podman-{}", podman.name)));
    let up = if made {
        podman.start().await
    } else {
        let init = init_run(podman.run(&init_args(&podman.name, &options()), FIRST_INIT_SECONDS), &data).await;
        up_after_init(init, async { podman.run(&podman.machine("inspect"), 60).await.is_ok() }, podman.start_again()).await
    };
    drop(hiding);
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
    let delegation = if beside_another(&podman).await { delegation_look() } else { delegation_script() };
    let controllers = delegated(&podman.sh(true, &delegation).await);
    // Every start: a session left down (S9.23: `failed` after a restart, `closing` without its
    // bus) is restarted once, even while the engine still answers; engine_up names what stays down.
    let _ = session_up(&podman).await;
    if let Err(answer) = engine_up(&podman).await {
        return json!({"ok": false, "runtime": "podman", "machine": podman.name, "error": answer});
    }
    // On every kernel, and before no_firewall_mode: its rules last only while the namespace is held.
    let host = lan_or_stopped(&podman, host).await;
    if host["host_blocked"] != true {
        return json!({
            "ok": false, "runtime": "podman", "machine": podman.name, "drives_hidden": hidden,
            "host_blocked": false, "host_block": host["host_block"],
            "error": format!("Ducky's Linux VM was stopped: {}.", host["host_block"].as_str().unwrap_or_default()),
        });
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
    settle_note(&podman).await;
    json!({
        "ok": true, "runtime": "podman", "path": podman.exe.to_string_lossy(), "version": version,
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
        Some(podman) => inspect(podman).await == Inspected::Running,
        None => false,
    };
    let answer = wsl::update_wsl(click).await;
    after_update(answer, ran, || async {
        match &podman {
            Some(podman) => {
                let may = tokio::task::spawn_blocking(super::engine::may_start).await;
                matches!(may, Ok(Ok(()))) && podman.start_again().await.is_ok()
            }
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
        let args = init_args("uefn-ducky-1a2b3c4d", &MachineOptions::default());
        assert_eq!(args, ["machine", "init", "uefn-ducky-1a2b3c4d", "--now", "--cpus", "2", "--memory", "2048", "--disk-size", "20"]);
        assert!(!args.iter().any(|arg| arg.contains("rootful") || arg.contains("privileged") || arg.starts_with("-v") || arg == "--volume"));
    }

    #[tokio::test]
    async fn a_made_machine_whose_first_start_failed_is_started_once_more() {
        let starts = std::cell::Cell::new(0);
        let start = |answer: Result<(), String>| {
            let starts = &starts;
            async move {
                starts.set(starts.get() + 1);
                answer
            }
        };
        let init = || Err("ssh never came up".to_string());
        assert_eq!(up_after_init(Ok(String::new()), async { true }, start(Ok(()))).await, Ok(()));
        assert_eq!(up_after_init(init(), async { false }, start(Ok(()))).await, Err("ssh never came up".into()), "nothing was made");
        assert_eq!(starts.get(), 0);
        assert_eq!(up_after_init(init(), async { true }, start(Ok(()))).await, Ok(()));
        let both = up_after_init(init(), async { true }, start(Err("still down".into()))).await.unwrap_err();
        assert!(both.starts_with("still down") && both.contains("ssh never came up"), "{both}");
        assert_eq!(starts.get(), 2);
    }

    #[tokio::test]
    async fn a_slow_download_of_linux_goes_on_and_a_hanging_one_ends() {
        let ms = Duration::from_millis;
        let dir = scratch();
        let file = dir.join("blob");
        // Longer than `still` in all, and never `still` without a new byte.
        let slow = async {
            for i in 1..=20usize {
                tokio::fs::write(&file, vec![0u8; i]).await.unwrap();
                tokio::time::sleep(ms(100)).await;
            }
            "made"
        };
        let at = dir.clone();
        let size = move || paths::dir_size(&at, 100);
        assert_eq!(while_it_moves(slow, size.clone(), ms(20), ms(1000)).await, Some("made"));
        let began = std::time::Instant::now();
        assert_eq!(while_it_moves(std::future::pending::<()>(), size, ms(20), ms(200)).await, None);
        assert!(began.elapsed() < Duration::from_secs(20));
        assert!(FIRST_INIT_SECONDS > INIT_STILL.as_secs() && super::super::engine::SETUP_LIMIT > Duration::from_secs(FIRST_INIT_SECONDS), "the set-up outlasts its download");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_chosen_disk_size_goes_into_machine_init() {
        let chosen = init_args("m", &MachineOptions { disk_gb: 60, ..Default::default() });
        assert_eq!(chosen[chosen.len() - 2..], ["--disk-size", "60"]);
        let default = init_args("m", &MachineOptions::default());
        assert_eq!(chosen[..chosen.len() - 1], default[..default.len() - 1], "nothing else changes");
    }

    #[test]
    fn a_start_uses_the_client_the_machine_runs_on() {
        use super::super::upgrade::{Client, Record};
        let (dir, pinned) = (scratch(), PathBuf::from("pinned"));
        let record = || Some(Record { current: Client { version: "5.4.0".into(), dir: dir.clone() }, rollback: None });
        let fallback = (pinned.clone(), wsl::PODMAN_VERSION.to_string());
        assert_eq!(client_bin(pinned.clone(), None), fallback, "a first start");
        assert_eq!(client_bin(pinned.clone(), record()), fallback, "its folder is gone");
        let bin = dir.join("usr").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("podman.exe"), "").unwrap();
        assert_eq!(client_bin(pinned, record()), (bin, "5.4.0".to_string()), "until the switch moved it");
        let _ = std::fs::remove_dir_all(dir);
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

    #[tokio::test]
    async fn two_machines_have_their_own_folder_name_note_and_turn() {
        let (one, two) = (scratch(), scratch());
        let of = |root: &Path| MachineOptions { data_dir: root.to_path_buf(), ..Default::default() };
        let shared = data_dir();
        assert_eq!(shared, crate::app_data_dir().join("vm").join("podman"), "the shared machine stays where it was");
        let look = || async { (data_dir(), machine_name(&data_dir()), turn()) };
        let (a, b) = (at(of(&one), look()).await, at(of(&two), look()).await);
        assert_eq!((a.0.clone(), b.0.clone()), (one.join("vm").join("podman"), two.join("vm").join("podman")));
        assert_ne!(a.1, b.1);
        // A set-up of one never waits for the other's; two of the same machine take turns.
        let _held = a.2.lock().await;
        assert!(b.2.try_lock().is_ok());
        assert!(at(of(&one), async { turn().try_lock_owned().is_err() }).await);
        // What ran before a stop is noted and dropped per machine.
        note_in(&a.0, vec![json!({"id": "a"})]);
        note_in(&b.0, vec![json!({"id": "b"})]);
        at_once(of(&one), forget_stopped);
        assert_eq!((read_note(&a.0).len(), at_once(of(&two), take_stopped)), (0, vec![json!({"id": "b"})]));
        assert_eq!(data_dir(), shared, "nothing stays behind");
        let _ = (std::fs::remove_dir_all(one), std::fs::remove_dir_all(two));
    }

    /// All WSL distros share one control-group tree: the second machine's user session fails while
    /// the first runs, whichever of the two is started last.
    #[tokio::test]
    async fn a_second_machine_comes_up_without_touching_the_session_the_first_one_holds() {
        for name in ["podman-uefn-ducky-1a2b3c4d", "podman-uefn-ducky-0f"] {
            assert!(is_sandbox_machine(name), "{name}");
        }
        for name in ["podman-uefn-ducky-1a2b3c4d-k8s", "uefn-ducky-1a2b3c4d", "podman-machine-default", "Ubuntu", "docker-desktop"] {
            assert!(!is_sandbox_machine(name), "{name}");
        }
        let beside = |infos| Fake { others: vec!["podman-uefn-ducky-1a2b3c4d".into()], ..Fake::with(infos, session_says("ducky-session: failed nobus", "ducky-session: active bus")) };
        let fake = beside(vec![Err("cannot connect to Podman".into()), Ok("up".into())]);
        assert_eq!(engine_up(&fake).await, Ok(()), "the engine is started by hand");
        let scripts = fake.scripts();
        assert!(scripts.iter().any(|(_, s)| s == HAND_START));
        assert!(!scripts.iter().any(|(_, s)| s.contains("systemctl kill") || s.contains("systemctl restart") || s.contains("systemctl start")), "{scripts:?}");
        assert!(!delegation_look().contains("systemctl") && delegation_look().contains(NO_PIDS_DROPIN));
        assert_eq!(delegation_look().matches("ducky-delegated:").count(), 1);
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
        for script in [script.as_str(), BETWEEN_BRIDGES_SCRIPT, node_lan_rules("10.89.0.0/24").as_str()] {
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
    async fn an_empty_address_list_is_asked_for_again_and_stays_a_refusal() {
        let ip = |text: &str| -> IpAddr { text.parse().unwrap() };
        for (answers, asked, dials) in [
            (vec![vec!["192.168.86.231"]], 1, 1),
            (vec![vec![], vec!["127.0.0.1"], vec!["127.0.0.1", "192.168.86.231"]], 3, 1),
            (vec![vec![], vec![], vec!["127.0.0.1"], vec!["192.168.86.231"]], 3, 0),
        ] {
            let count = std::cell::Cell::new(0);
            let ask = || {
                let said: Vec<IpAddr> = answers[count.get()].iter().map(|a| ip(a)).collect();
                count.set(count.get() + 1);
                async move { Ok(said) }
            };
            let found = asked_again(ask, Duration::ZERO, ONE_ASK, ALL_ASKS).await;
            assert_eq!((count.get(), found.map_or(0, |found| dialable(&found).len())), (asked, dials), "{answers:?}");
        }
        // No address to dial, whatever the reason: no block, so no VM, nothing is sent to it, and
        // the refusal says why.
        for (said, why) in [
            (Ok(vec![]), "PowerShell answered with an empty list, asked 3 times"),
            (Ok(vec![ip("127.0.0.1")]), "PowerShell listed only addresses like 127.0.0.1, asked 3 times"),
            (Err("PowerShell did not start: os error 2"), "PowerShell did not start: os error 2, asked 3 times"),
        ] {
            let silent = Fake::new(vec![Ok("up".into())], Ok("ducky-host-rules:4:4\n".into()));
            let ask = || {
                let said = said.clone().map_err(String::from);
                async move { said }
            };
            let refused = host_status(block_listed(&silent, asked_again(ask, Duration::ZERO, ONE_ASK, ALL_ASKS).await).await);
            assert_eq!(refused["host_blocked"], false);
            assert!(refused["host_block"].as_str().unwrap().ends_with(&format!("Windows listed none of the PC's own addresses ({why})")), "{refused}");
            assert!(silent.scripts().is_empty());
        }
    }

    #[tokio::test]
    async fn asks_that_hang_end_within_one_limit() {
        let ms = Duration::from_millis;
        let count = std::cell::Cell::new(0);
        // The first and second hang, a third would answer: there is no time left for it.
        let ask = || {
            count.set(count.get() + 1);
            let hangs = count.get() < 3;
            async move {
                if hangs {
                    std::future::pending::<()>().await;
                }
                Ok(vec!["192.168.86.231".parse().unwrap()])
            }
        };
        let began = std::time::Instant::now();
        let why = asked_again(&ask, ms(20), ms(1000), ms(1500)).await.unwrap_err();
        let took = began.elapsed();
        assert!(took >= ms(1490) && took < ms(1500) + ONE_ASK / 3, "{took:?}");
        assert_eq!(why, "PowerShell took longer than 1 s, asked twice");
        // One that hangs and then answers is good.
        count.set(1);
        assert_eq!(asked_again(&ask, Duration::ZERO, ms(50), ms(10_000)).await.unwrap().len(), 1);
        // What is left for stopping the machine again.
        assert!(ONE_ASK < ALL_ASKS && ALL_ASKS * 4 <= super::super::engine::START_LIMIT);
    }

    #[test]
    fn powershells_own_error_is_told_without_an_address() {
        let error = "\r\nGet-NetIPAddress : 192.168.86.231 (fe80::1c2d:3e4f%12) is not there: 0x80041002.\r\nAt line:1 char:2\r\n";
        assert_eq!(
            listed_addresses(Some(1), "", error).unwrap_err(),
            "PowerShell ended with an error: Get-NetIPAddress : (an address) ((an address)) is not there: 0x80041002."
        );
        assert_eq!(listed_addresses(Some(5), "127.0.0.1\r\n", "").unwrap_err(), "PowerShell ended with exit code 5");
        // An address it did print counts, whatever else it said.
        assert_eq!(listed_addresses(Some(1), "fe80::1%4\r\n172.27.240.1\r\n", error).unwrap().len(), 1);
        assert_eq!(listed_addresses(Some(0), "", ""), Ok(vec![]));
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

    /// What the holder prints when every range is loaded.
    fn all_ranges() -> String {
        PRIVATE_RANGES.iter().map(|range| format!("ducky-lan:{range}\n")).collect()
    }

    #[test]
    fn the_home_ranges_are_rejected_for_containers() {
        let holder = lan_holder();
        for range in PRIVATE_RANGES {
            let family = if range.contains(':') { "ip6" } else { "ip" };
            assert!(holder.contains(&format!("'{family} daddr {range} reject'")), "{range}\n{holder}");
        }
        let at = |text: &str| holder.find(text).unwrap_or_else(|| panic!("{text}\n{holder}"));
        // Answers, neighbour discovery and traffic to a bridge pass before the first reject.
        for pass in ["ct state established,related accept", "icmpv6 type { 135, 136 } accept", "oifname \"podman*\" accept", "dport 53 accept"] {
            assert!(at(pass) < at(" reject'"), "{pass}");
        }
        assert!(holder.contains("type filter hook forward") && holder.contains("| nft -f - && nft list table inet ducky_lan"));
        // The shell that loaded the rules stays: Podman deletes the namespace with its last user.
        assert!(holder.ends_with("exec sleep infinity"));
        let script = lan_script();
        assert!(script.contains("setsid nohup podman unshare --rootless-netns sh -c ") && script.contains("< /dev/null &"));
        assert!(script.find("setsid nohup").unwrap() < script.find("kill $old").unwrap(), "the new holder is in before the old one goes");
        for script in [&holder, &script] {
            assert!(!script.contains('\n') && !script.contains("chain fwd") && !script.contains(" fwd "), "{script}");
        }
        // At every start, on every kernel, before the rules that need the held namespace.
        let source = include_str!("windows.rs");
        let body = &source[source.find("pub async fn ensure_ready").unwrap()..];
        let lan = body.find("lan_or_stopped(&podman, host)").unwrap();
        assert!(body.find("engine_up(&podman)").unwrap() < lan && lan < body.find("if !absent_modules(&fib)").unwrap());
        let again = &source[source.find("pub async fn block_host_again").unwrap()..];
        assert!(again[..again.find("\n}\n").unwrap()].contains("lan_or_stopped(&podman, host)"), "a machine left running too");
    }

    #[tokio::test]
    async fn the_shared_wsl_namespace_gets_no_home_range() {
        let pc: Vec<IpAddr> = vec!["192.168.86.231".parse().unwrap()];
        for script in [host_block_script(&pc), LAN_MODULES_SCRIPT.to_string()] {
            for range in PRIVATE_RANGES {
                assert!(!script.contains(range), "{range} in a root script: {script}");
            }
        }
        // The ranges are sent as the user, inside the rootless namespace only.
        let fake = Fake::with(vec![Ok("up".into())], Box::new(|_, _: &str| Ok(all_ranges())));
        assert_eq!(block_lan(&fake).await, Ok(()));
        let with_ranges: Vec<_> = fake.scripts().into_iter().filter(|(_, script)| script.contains(PRIVATE_RANGES[0])).collect();
        assert_eq!(with_ranges.len(), 1);
        assert!(!with_ranges[0].0, "never root");
        let (before, _) = with_ranges[0].1.split_once("podman unshare --rootless-netns sh -c '").unwrap();
        assert!(!before.contains("nft"), "{before}");
    }

    #[tokio::test]
    async fn the_default_network_passes_the_chain() {
        let script = bridge_default_script();
        assert!(script.contains(BRIDGE_DROPIN) && script.contains("[containers]\nnetns=\"bridge\"\n"), "{script}");
        assert!(script.contains("\nlog_driver=\"k8s-file\"\nlog_size_max=104857600\n"), "a log of its own, never the shared journal: {script}");
        assert_ne!(BRIDGE_DROPIN, NO_FIREWALL_DROPIN);
        assert_ne!(BRIDGE_DROPIN, NO_PIDS_DROPIN, "each setting has its own file: one never drops another");
        let says = |dropin: &'static str| -> Says { Box::new(move |_, script: &str| Ok(if script.contains(BRIDGE_DROPIN) { dropin.into() } else { all_ranges() })) };
        // New: the engine restarts once to read it, before the rules are loaded.
        let fake = Fake::with(vec![Ok("up".into())], says("ducky-dropin-new"));
        assert_eq!(block_lan(&fake).await, Ok(()));
        let sent = fake.scripts();
        let at = |wanted: &str| sent.iter().position(|(_, script)| script == wanted).unwrap();
        assert!(sent[at(&script)].0, "root writes it");
        assert!(at(&script) < at(STOP_ENGINE) && at(STOP_ENGINE) < at(&lan_script()));
        // Kept: nothing restarts.
        let kept = Fake::with(vec![Ok("up".into())], says("ducky-dropin-kept"));
        assert_eq!(block_lan(&kept).await, Ok(()));
        assert!(!kept.scripts().iter().any(|(_, script)| script == STOP_ENGINE));
        // Not written: a plain container would skip the rules, so the machine is not ready.
        let refused = Fake::with(vec![Ok("up".into())], Box::new(|_, script: &str| if script.contains(BRIDGE_DROPIN) { Err("read-only file system".into()) } else { Ok(all_ranges()) }));
        assert!(block_lan(&refused).await.is_err());
    }

    #[test]
    fn the_cluster_rule_names_its_own_subnet() {
        let rules = node_lan_rules("10.89.7.0/24");
        let (pods, node) = rules.split_once("chain ducky_lan_node").unwrap();
        for chain in [pods, node] {
            for own in ["10.89.7.0/24", KIND_PODS, KIND_SERVICES] {
                let pass = chain.find(&format!("ip daddr {own} accept\n")).unwrap_or_else(|| panic!("{own}\n{chain}"));
                assert!(pass < chain.find(" reject\n").unwrap(), "{own} before the first reject");
            }
            assert_eq!(chain.matches(" reject\n").count(), PRIVATE_RANGES.len());
        }
        assert!(pods.contains("hook forward") && node.contains("hook output") && node.contains("oifname \"lo\" accept"));
        assert!(!rules.contains("podman"), "the person's own Podman uses that name");
        assert_eq!(rules.matches('{').count(), rules.matches('}').count());
        // Read back: both chains, every range.
        assert_eq!(node_lan_closed(&rules), Ok(()));
        assert!(node_lan_closed(pods).unwrap_err().contains(PRIVATE_RANGES[0]), "a hostNetwork pod would get out");
        assert!(node_lan_closed("").is_err());
    }

    #[test]
    fn only_port_53_of_the_name_server_passes() {
        let holder = lan_holder();
        // The servers of the namespace's own resolv.conf, and nothing but an address.
        assert!(holder.contains("/etc/resolv.conf") && holder.contains("*[!0-9a-fA-F:.]*) ;;"));
        let accepts: Vec<&str> = holder.split("echo \"").skip(1).filter_map(|rest| rest.split('"').next()).collect();
        assert_eq!(accepts, ["ip6 daddr $a meta l4proto { tcp, udp } th dport 53 accept", "ip daddr $a meta l4proto { tcp, udp } th dport 53 accept"]);
        assert_eq!(holder.matches("daddr $a").count(), 2);
    }

    #[tokio::test]
    async fn a_missing_range_is_not_ready() {
        assert_eq!(lan_closed(&all_ranges()), Ok(()));
        for range in PRIVATE_RANGES {
            let said = all_ranges().replace(&format!("ducky-lan:{range}\n"), "");
            let why = lan_closed(&said).unwrap_err();
            assert!(why.contains(range), "{why}");
            let fake = Fake::new(vec![Ok("up".into())], Ok(said));
            let host = with_lan(host_status(Ok(8)), block_lan(&fake).await);
            assert_eq!(host["host_blocked"], false);
            assert!(host["host_block"].as_str().unwrap().contains("home network is not closed"), "{host}");
        }
        // Nothing loaded: nft's own words are in the answer.
        let why = lan_closed("/dev/stdin:6:1-28: Error: Could not process rule\n").unwrap_err();
        assert!(why.contains(PRIVATE_RANGES[0]) && why.contains("Could not process rule"), "{why}");
        assert!(lan_closed("").is_err());
        let closed = with_lan(host_status(Ok(8)), Ok(()));
        assert_eq!(closed["host_blocked"], true);
        assert!(closed["host_block"].as_str().unwrap().contains("home network"));
    }

    /// `podman container inspect` as Podman 6 prints it, cut to what is read.
    fn up_container(id: &str, name: &str, network: &str, labels: Value) -> Value {
        json!({"Id": id, "Name": name, "State": {"Status": "running", "Running": true}, "Config": {"Labels": labels}, "HostConfig": {"NetworkMode": network}})
    }

    #[test]
    fn what_ran_before_an_update_is_noted_and_a_single_run_is_not() {
        let stack = |chat: &str| json!({"com.docker.compose.project": "ducky-1-shop", "ducky.chat": chat});
        let mut ended = up_container("e", "ducky-1-shop-old", "bridge", stack("c1"));
        ended["State"]["Running"] = json!(false);
        let said = json!([
            up_container("a", "/ducky-1-shop-web", "bridge", stack("c1")),
            up_container("b", "ducky-c1-notes", "pasta", json!({"ducky.container": "notes", "ducky.chat": "c1"})),
            up_container("r", "ducky-c1-run-3", "bridge", json!({"ducky.run": "7", "ducky.chat": "c1"})),
            up_container("x", "ducky-c1", "bridge", json!({"ducky.box": "1", "ducky.chat": "c1"})),
            ended,
        ]);
        let kept = kept_running(&said.to_string(), &[]);
        assert_eq!(kept.iter().map(|c| c["id"].as_str().unwrap()).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(kept[0], json!({"id": "a", "name": "ducky-1-shop-web", "chat": "c1", "network": "bridge"}));
        assert!(kept_running("", &[]).is_empty() && kept_running("Error: no such container", &[]).is_empty());

        let dir = scratch();
        std::fs::create_dir_all(&dir).unwrap();
        note_in(&dir, kept.clone());
        note_in(&dir, vec![kept[0].clone()]);
        assert_eq!(read_note(&dir), kept, "each once");
        // The machine stayed up and one of them went down with the engine.
        assert_eq!(still_gone(kept.clone(), &kept[..1]), [kept[1].clone()]);
        std::fs::remove_file(dir.join(RAN)).unwrap();
        note_in(&dir, Vec::new());
        assert!(!dir.join(RAN).exists(), "nothing ran: no note");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_played_pods_container_is_noted_with_its_pods_network_and_chat() {
        // As Podman 6.2.1 answered live: no label anywhere, the network is the infra container's.
        let member = |id: &str, name: &str| {
            let mut c = up_container(id, name, "container:i1", Value::Null);
            c["Pod"] = json!("p1");
            c
        };
        let mut infra = up_container("i1", "3ca44e1448c5-infra", "bridge", Value::Null);
        (infra["Pod"], infra["IsInfra"]) = (json!("p1"), json!(true));
        let owners = [("ducky-c1-shop".to_string(), "c1".to_string())];
        let said = json!([infra, member("m", "ducky-c1-shop-cache"), member("o", "someone-elses-cache")]).to_string();
        assert_eq!(kept_running(&said, &owners), [json!({"id": "m", "name": "ducky-c1-shop-cache", "chat": "c1", "network": "bridge"})]);
        assert!(kept_running(&said, &[]).is_empty(), "a pod no chat played");
        // Its infra container is not in the answer: noted, and start_again only names it.
        let alone = kept_running(&json!([member("m", "ducky-c1-shop-cache")]).to_string(), &owners);
        assert_eq!(alone[0]["network"], Value::Null);
        assert_eq!(start_again(&alone, &|_, _| Ok(()), &|_| panic!("never started"))["started_again"], json!([]));
    }

    #[test]
    fn what_went_down_with_the_vm_is_named_by_the_persons_names() {
        let row = |name: &str, state: &str, ended: u64, labels: Value| json!({"Names": [name], "State": state, "ExitedAt": ended, "IsInfra": false, "Labels": labels, "PodName": ""});
        let service = json!({"com.docker.compose.project": "ducky-45a4f329-my-shop", "com.docker.compose.service": "cache"});
        let mut pod = row("ducky-1a2b3c4d-web-app", "exited", 990, Value::Null);
        pod["PodName"] = json!("ducky-1a2b3c4d-web");
        let mut infra = pod.clone();
        infra["IsInfra"] = json!(true);
        let ps = json!([
            row("ducky-45a4f329-my-shop-cache-1", "exited", 995, service.clone()),
            row("ducky-c1-lonely-1", "exited", 995, json!({"ducky.container": "lonely"})),
            row("ducky-c1-up-1", "running", 0, json!({"ducky.container": "up"})),
            row("ducky-c1-old-1", "exited", 1000 - ENDED_LATELY, json!({"ducky.container": "old"})),
            row("ducky-c1-run-3", "exited", 995, json!({"ducky.run": "7"})),
            pod, infra,
        ]);
        assert_eq!(ended_lately(&ps.to_string(), 1000), ["my-shop/cache", "lonely", "web-app"]);
        assert!(ended_lately("", 1000).is_empty());
    }

    #[test]
    fn what_a_stop_took_down_runs_again_or_is_named() {
        let one = |id: &str, network: &str, chat: &str| json!({"id": id, "name": format!("shop-{id}"), "network": network, "chat": chat});
        let asked = std::cell::RefCell::new(Vec::new());
        // As Podman answers: web can't start before the database it shares a network with.
        let start = |id: &str| {
            let mut asked = asked.borrow_mut();
            asked.push(id.to_string());
            if id == "web" && !asked.iter().any(|a| a == "db") { Err("dependency not running".to_string()) } else { Ok(()) }
        };
        let may = |chat: &str, _: &str| if chat == "closed" { Err("it is from before this project's network rule.".to_string()) } else { Ok(()) };
        let out = start_again(&[one("web", "bridge", "c1"), one("db", "bridge", "c1"), one("old", "pasta", "c1"), one("ruled", "bridge", "closed")], &may, &start);
        assert_eq!(out["started_again"], json!(["shop-db", "shop-web"]));
        assert_eq!(*asked.borrow(), ["web", "db", "web"], "the home network and the project's rule come first");
        let note = out["note"].as_str().unwrap();
        assert!(note.contains("Started again: shop-db, shop-web.") && note.contains("shop-old (it was made before") && note.contains("shop-ruled (it is from before this project's network rule)"), "{note}");
    }

    #[test]
    fn whatever_may_stop_a_running_machine_notes_it_first() {
        let source = include_str!("windows.rs");
        let body = |head: &str| {
            let body = &source[source.find(head).unwrap()..];
            &body[..body.find("\n}\n").unwrap()]
        };
        let again = body("pub async fn block_host_again");
        assert!(again.find("note_running(&podman)").unwrap() < again.find("blocked_or_stopped(&podman)").unwrap());
        let ready = body("pub async fn ensure_ready");
        assert!(ready.find("note_running(&podman)").unwrap() < ready.find("podman.start()").unwrap());
        assert!(ready.find("settle_note(&podman)").unwrap() > ready.rfind("\"ok\": false").unwrap(), "only a start that worked drops what still runs");
    }

    #[test]
    fn wsl_exec_is_never_used() {
        let exec = ["--", "exec"].concat();
        let distro = ["\"-", "d\""].concat();
        for source in [include_str!("windows.rs"), include_str!("../wsl.rs")] {
            assert!(!source.contains(&exec) && !source.contains(&distro));
        }
        assert!(include_str!("windows.rs").contains("self.machine(\"ssh\")"));
        // The one call into the distro itself: root's, which leaves the user's session alone.
        let long = ["\"--", "distribution\""].concat();
        let source = include_str!("windows.rs");
        assert_eq!(source.matches(&long).count(), 1);
        assert!(source.contains(&[&long, ", &format!(\"podman-{machine}\"), \"--user\", \"root\", \"sh\"]"].concat()));
    }

    /// GitHub, Dec 28 2026: another program had booted the distro, Podman said "already running",
    /// and Windows ended it minutes later under Ducky's work.
    #[tokio::test]
    async fn a_vm_something_else_started_is_kept_on_and_duckys_own_is_left_alone() {
        let kept = std::cell::Cell::new(0);
        let keep_on = |answer: Result<(), String>| {
            let kept = &kept;
            move || async move {
                kept.set(kept.get() + 1);
                answer
            }
        };
        let running = || Err("podman machine start: Error: unable to start \"m\": already running".to_string());
        assert_eq!(started(running(), keep_on(Ok(()))).await, Ok(()));
        assert_eq!(kept.get(), 1, "it ran, and nothing of Podman's start held it");
        assert_eq!(started(running(), keep_on(Err("no".into()))).await, Err("no".into()), "never used unheld");
        kept.set(0);
        assert_eq!(started(Ok("Machine \"m\" started successfully".into()), keep_on(Ok(()))).await, Ok(()));
        assert_eq!(started(Err("no disk".into()), keep_on(Ok(()))).await, Err("no disk".into()));
        assert_eq!(kept.get(), 0, "Podman's own start holds it, and one that failed has nothing to hold");
    }

    #[cfg(unix)]
    #[test]
    fn the_bootstrap_runs_only_where_nothing_keeps_the_distro_on() {
        // A stand-in /proc: process 1, and each `sleep infinity` with its process ids' namespace
        // and its control group (the last two as WSL 3.0.5 shows them).
        let proc = scratch();
        for (pid, space, group) in [(1, 1, "0::/init.scope"), (50, 1, "0::/user.slice/user-0.slice/session-3.scope"), (60, 7, "0::/kubelet/pod1"), (70, 1, "0::/non-systemd"), (80, 1, "0::/")] {
            let at = proc.join(pid.to_string());
            std::fs::create_dir_all(at.join("ns")).unwrap();
            std::os::unix::fs::symlink(format!("pid:[{space}]"), at.join("ns/pid")).unwrap();
            std::fs::write(at.join("cgroup"), format!("{group}\n")).unwrap();
        }
        // `ps` lists these processes; the bootstrap says that it ran.
        let says = |processes: &str, legacy: &str, bootstrap: &str| {
            let script = format!("ps() {{ printf '%s\\n' {processes}; }}\n{}", keep_on_script(bootstrap, legacy, &proc.to_string_lossy()));
            let out = std::process::Command::new("sh").args(["-c", &script]).output().unwrap();
            (out.status.success(), String::from_utf8(out.stdout).unwrap())
        };
        let now = |processes: &str| says(processes, "/no/such/file", "echo booted");
        let ran = (true, "booted\nducky-kept-on\n".to_string());
        let held = (true, String::new());
        assert_eq!(now("'  1     0 /sbin/init' ' 40     0 sshd: core'"), ran);
        assert_eq!(now("' 70  1000 sleep infinity' ' 80 100999 sleep infinity'"), ran, "a chat's box, the home network's rules: never root");
        assert_eq!(now("' 50     0 sleep infinity'"), ran, "one that came over ssh");
        assert_eq!(now("' 60     0 sleep infinity'"), ran, "a pod's, in the rootful cluster machine");
        assert_eq!(now("' 70     0 sleep 15' ' 80     0 bash sleep infinity'"), ran);
        assert_eq!(now("'  1     0 /sbin/init' ' 60     0 sleep infinity' ' 70     0 sleep infinity'"), held, "Podman's own start, or this one before");
        assert_eq!(now("' 80     0 sleep infinity'"), held, "an older WSL");
        assert_eq!(says("'  1     0 /init'", "/", "echo booted"), held, "an older machine has its own way");
        assert_eq!(says("'  1     0 /sbin/init'", "/no/such/file", "false"), (false, String::new()), "a bootstrap that fails is told");
        let _ = std::fs::remove_dir_all(&proc);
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
        let drop = r#"iifname \"podman*\" oifname \"podman*\" drop"#;
        assert!(BETWEEN_BRIDGES_SCRIPT.contains("hook forward") && BETWEEN_BRIDGES_SCRIPT.contains(drop));
        assert!(BETWEEN_BRIDGES_SCRIPT.contains("\"delete table inet ducky_bridges\""), "rebuilt, never stacked");
        // The services of one stack still reach each other: a bridge to itself passes first.
        let same = BETWEEN_BRIDGES_SCRIPT.find("iifname . oifname { $same } accept").unwrap();
        assert!(same < BETWEEN_BRIDGES_SCRIPT.find(drop).unwrap());
        assert!(BETWEEN_BRIDGES_SCRIPT.contains(r#"\"podman%s\" . \"podman%s\", " $i $i"#), "the same bridge on both sides");
        assert_eq!(BETWEEN_BRIDGES_SCRIPT.matches('\'').count(), 2, "one shell word for the namespace's shell");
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
    fn the_api_is_dialled_inside_the_machine() {
        let args = dial_args("uefn-ducky-1a2b3c4d");
        assert_eq!(args[..5], ["machine", "ssh", "uefn-ducky-1a2b3c4d", "sh", "-c"]);
        assert!(args[5].starts_with('\'') && args[5].ends_with('\''), "one word for the machine's shell: {}", args[5]);
        assert!(DIAL.contains("exec podman --url \"unix://") && DIAL.ends_with("system dial-stdio"));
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
    }

    #[test]
    fn an_unread_inspect_never_makes_the_machine_again() {
        let ok = |text: &str, made: bool| inspected(&Ok(text.into()), made);
        let err = |text: &str, made: bool| inspected(&Err(text.into()), made);
        assert_eq!(ok(r#"[{"Name":"m","State":"running"}]"#, true), Inspected::Running);
        assert_eq!(ok(r#"[{"State":"stopped"}]"#, true), Inspected::Made);
        for cut in ["", "[]", r#"[{"Name":"m","Sta"#] {
            assert_eq!((ok(cut, true), ok(cut, false)), (Inspected::Unread, Inspected::Unread), "{cut}");
        }
        for made in [true, false] {
            assert_eq!(err("podman machine inspect took longer than 60 s", made), Inspected::Unread);
            assert_eq!(err("podman machine inspect: Error: m: VM does not exist", made), Inspected::Missing, "really gone");
        }
        assert_eq!((err("out of memory", true), err("no config yet", false)), (Inspected::Unread, Inspected::Missing));
        // Set-up ends there: before a start, and before `machine init`.
        let source = include_str!("windows.rs");
        let ready = &source[source.find("pub async fn ensure_ready").unwrap()..];
        let unread = ready.find("seen == Inspected::Unread").unwrap();
        assert!(unread < ready.find("podman.start()").unwrap() && unread < ready.find("&init_args(").unwrap());
    }

    #[tokio::test]
    async fn without_wsl_the_answer_is_the_wsl_reason() {
        let state = wsl::state().await;
        let Some(reason) = state.reason() else {
            return; // this PC has WSL; the gate itself is covered in wsl::tests
        };
        if state == wsl::WslState::NoVirtualization {
            return; // Windows names its own reason then (wsl::tests)
        }
        let answer = ensure_ready().await;
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["error"], reason);
        assert_eq!(answer["wsl"], state.label());
    }
}
