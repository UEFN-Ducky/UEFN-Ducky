//! The ports of a running service: opened on this PC without making its container again, and
//! one port at a time to the home network.
//!
//! Podman adds no port to a running container. A small helper container joins the target's own
//! network ([`helper_args`]), and each connection to a listener on this PC's loopback runs
//! `podman exec -i <helper>` with `relay.rs`'s own small script ([`Exec`]). An opened port
//! is remembered ([`Ports`]): it closes when the container stops and opens again, on the same
//! number, when it runs again.
//!
//! A port is open on this PC's loopback only. For a phone, the person (never an agent) opens
//! one to the home network for [`LASTS`]: a listener on this PC's own address there ([`Doors`]),
//! each connection passed to `127.0.0.1:<port>`. It closes after its time, when its container
//! stops and when the network changes, and never opens on a network Windows calls public.
//! It only lets connections in: the container reaches nothing new.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use super::inventory::{self, Row};
use super::panel::{refusal, unsupported};
use super::relay::{self, Opening, Relays, Spawner};
use super::{names, platform_notice, rows, vm};
use crate::api::Api;

type Fields = Map<String, Value>;
/// (container row, port inside the container).
type Key = (String, u16);
/// Is it still right to stay open? Asked with the number of the look; it may block.
type Still = Arc<dyn Fn(u32) -> bool + Send + Sync>;

/// How long a port stays open to the home network.
const LASTS: Duration = Duration::from_secs(3600);
/// How often an open port is looked at again.
const LOOK: Duration = Duration::from_secs(5);
/// Podman is asked on every 4th look (20 s), the network's kind on every 12th (a minute): each
/// starts a program. This PC's address and the listed rows are read on every look.
const ASK_PODMAN: u32 = 4;
const ASK_NETWORK: u32 = 12;
/// Connections one port to the home network holds at once.
const MAX_LIVE: usize = 64;

const PUBLIC: &str = "This PC's network is set to public, so no port opens to it.";
const ONLY_YOU: &str = "Only the person can open a port to the home network. The Ports card of this container now shows that you ask.";

/// The network this PC is on.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Net {
    ip: Ipv4Addr,
    /// What tells it from another network that hands out the same address.
    id: String,
    public: bool,
}

/// May a port open to this network?
fn usable(net: &Net) -> Result<(), String> {
    if net.public {
        return Err(PUBLIC.into());
    }
    if !net.ip.is_private() {
        return Err(format!("{} is not a home network's address, so no port opens to it.", net.ip));
    }
    Ok(())
}

/// This PC's address on its network. Connecting a UDP socket sends nothing: it only picks the way.
fn local_ip() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// `<category>|<which network>` as [`home_network`] asks Windows. Anything unknown is refused.
#[cfg(any(windows, test))]
fn windows_net(ip: Ipv4Addr, text: &str) -> Result<Net, String> {
    match text.trim().split_once('|') {
        Some((kind @ ("Public" | "Private" | "DomainAuthenticated"), id)) => Ok(Net { ip, id: id.to_string(), public: kind == "Public" }),
        _ => Err("Windows didn't say whether this network is private, so no port opens to it.".into()),
    }
}

/// The network this PC is on now (blocking: it starts PowerShell).
#[cfg(windows)]
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn home_network() -> Result<Net, String> {
    use std::os::windows::process::CommandExt;
    let ip = local_ip().ok_or("This PC is on no network.")?;
    let windows = std::env::var_os("SystemRoot").map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from);
    let ask = format!(
        "$a = Get-NetIPAddress -AddressFamily IPv4 -IPAddress {ip} -ErrorAction Stop | Select-Object -First 1; \
         $p = Get-NetConnectionProfile -InterfaceIndex $a.InterfaceIndex -ErrorAction Stop | Select-Object -First 1; \
         \"$($p.NetworkCategory)|$($p.InstanceID)|$($p.Name)\""
    );
    let out = std::process::Command::new(windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", &ask])
        // Its own modules, not PowerShell 7's, when Ducky was started from there.
        .env_remove("PSModulePath")
        .stdin(std::process::Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .map_err(|error| format!("Windows couldn't be asked about this network: {error}"))?;
    windows_net(ip, &String::from_utf8_lossy(&out.stdout))
}

/// The network this PC is on now: Linux has no public or private, so its router names it.
#[cfg(target_os = "linux")]
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn home_network() -> Result<Net, String> {
    let ip = local_ip().ok_or("This PC is on no network.")?;
    let routes = std::fs::read_to_string("/proc/net/route").map_err(|error| format!("This PC's network couldn't be read: {error}"))?;
    Ok(Net { ip, id: linux_router(&routes).ok_or("This PC's network has no router.")?, public: false })
}

/// The adapter and router of the default route in `/proc/net/route`.
// ponytail: another router with the same address on the same adapter reads as the same network;
// its hardware address from /proc/net/arp would tell them apart, but that entry comes and goes.
#[cfg(any(target_os = "linux", test))]
fn linux_router(routes: &str) -> Option<String> {
    routes.lines().skip(1).map(|line| line.split_whitespace().collect::<Vec<_>>()).find(|f| f.len() > 2 && f[1] == "00000000").map(|f| format!("{} {}", f[0], f[2]))
}

/// The network this Mac is on now: macOS has no public or private either, so its router names it.
#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn home_network() -> Result<Net, String> {
    let ip = local_ip().ok_or("This Mac is on no network.")?;
    let out = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("This Mac's network couldn't be read: {error}"))?;
    Ok(Net { ip, id: mac_router(&String::from_utf8_lossy(&out.stdout)).ok_or("This Mac's network has no router.")?, public: false })
}

/// The adapter and router in `route -n get default`. A VPN that takes all traffic has an adapter
/// and no router there: None, so no port opens to it.
#[cfg(any(target_os = "macos", test))]
fn mac_router(text: &str) -> Option<String> {
    let field = |name: &str| text.lines().filter_map(|line| line.trim().split_once(':')).find(|(key, _)| *key == name).map(|(_, value)| value.trim());
    let router = field("gateway")?.parse::<Ipv4Addr>().ok()?;
    Some(format!("{} {router}", field("interface").filter(|adapter| !adapter.is_empty())?))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn home_network() -> Result<Net, String> {
    Err("Ducky can't read this system's network, so no port opens to it.".into())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// One port open to the home network; dropping it closes it with its connections.
struct Door {
    chat: String,
    /// Where the home network reaches it.
    ip: Ipv4Addr,
    port: u16,
    /// The port on this PC's loopback it leads to.
    to: u16,
    until_ms: u64,
    task: tokio::task::AbortHandle,
}

impl Drop for Door {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Every port open to the home network, and those an agent asked for (with its chat).
#[derive(Default)]
struct Doors {
    open: Mutex<HashMap<Key, Door>>,
    asked: Mutex<HashMap<Key, String>>,
}

static DOORS: LazyLock<Doors> = LazyLock::new(Doors::default);

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Doors {
    /// Open `key` on `net` for `lasts`; one already open to the same port stays as it is.
    async fn share(&self, key: Key, chat: &str, to: u16, net: &Net, lasts: Duration, still: Still) -> Result<(), String> {
        usable(net)?;
        self.open_on(key, chat, to, net.ip, lasts, LOOK, still).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_on(&self, key: Key, chat: &str, to: u16, ip: Ipv4Addr, lasts: Duration, look: Duration, still: Still) -> Result<(), String> {
        let same = |door: &Door| !door.task.is_finished() && door.to == to && door.ip == ip;
        if held(&self.open).get(&key).is_some_and(same) {
            return Ok(());
        }
        // The same number when it is free on that address, else any.
        let same_number = if relay::answered(ip, to).await { None } else { TcpListener::bind((ip, to)).await.ok() };
        let listener = match same_number {
            Some(listener) => listener,
            None => TcpListener::bind((ip, 0)).await.map_err(|error| format!("No port could be opened on {ip}: {error}"))?,
        };
        let port = listener.local_addr().map_err(|error| error.to_string())?.port();
        let mut open = held(&self.open);
        if open.get(&key).is_some_and(same) {
            return Ok(()); // another click opened it meanwhile
        }
        let until_ms = now_ms() + lasts.as_millis() as u64;
        let task = tokio::spawn(serve(listener, to, over(until_ms, lasts, look, still))).abort_handle();
        open.insert(key.clone(), Door { chat: chat.into(), ip, port, to, until_ms, task });
        drop(open);
        held(&self.asked).remove(&key);
        Ok(())
    }

    fn close(&self, key: &Key) -> bool {
        held(&self.open).remove(key).is_some()
    }

    /// Close `chat`'s ports and forget what it asked for; `""` = every chat's.
    fn close_chat(&self, chat: &str) -> usize {
        let keep = |owner: &str| !chat.is_empty() && owner != chat;
        held(&self.asked).retain(|_, owner| keep(owner));
        let mut open = held(&self.open);
        let before = open.len();
        open.retain(|_, door| keep(&door.chat));
        before - open.len()
    }

    /// `{url, closes_at_ms}` while `key` is open, else null.
    fn shown(&self, key: &Key) -> Value {
        let mut open = held(&self.open);
        open.retain(|_, door| !door.task.is_finished());
        open.get(key).map_or(Value::Null, |door| json!({"url": format!("http://{}:{}", door.ip, door.port), "closes_at_ms": door.until_ms}))
    }

    fn ask(&self, key: Key, chat: &str) {
        held(&self.asked).insert(key, chat.into());
    }

    fn asked(&self, key: &Key) -> bool {
        held(&self.asked).contains_key(key)
    }
}

/// Ends when the time is up or `still` says no. The wall clock counts a sleep of the PC, the
/// other one holds when the wall clock is set back.
async fn over(until_ms: u64, lasts: Duration, look: Duration, still: Still) {
    let end = Instant::now() + lasts;
    let mut looks = 0u32;
    loop {
        let left = Duration::from_millis(until_ms.saturating_sub(now_ms())).min(end.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            return;
        }
        tokio::time::sleep(look.min(left)).await;
        looks = looks.wrapping_add(1);
        let still = Arc::clone(&still);
        if !tokio::task::spawn_blocking(move || still(looks)).await.unwrap_or(false) {
            return;
        }
    }
}

/// Is the caller in the home network (or this PC itself)?
fn from_home(from: IpAddr) -> bool {
    matches!(from, IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() || ip.is_loopback())
}

/// Passes each connection to `127.0.0.1:<to>` until `over` ends; the live ones end with it.
async fn serve(listener: TcpListener, to: u16, over: impl std::future::Future<Output = ()>) {
    let mut live = JoinSet::new();
    tokio::pin!(over);
    loop {
        tokio::select! {
            () = &mut over => return,
            Some(_) = live.join_next() => {}
            got = listener.accept() => match got {
                Ok((mut phone, from)) if from_home(from.ip()) && live.len() < MAX_LIVE => {
                    live.spawn(async move {
                        if let Ok(mut service) = TcpStream::connect((Ipv4Addr::LOCALHOST, to)).await {
                            let _ = tokio::io::copy_bidirectional(&mut phone, &mut service).await;
                        }
                    });
                }
                Ok(_) => {} // dropped: closed at once
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }
}

/// What one container says about its ports.
#[derive(Debug, Default, PartialEq, Eq)]
struct Look {
    running: bool,
    /// Port inside → port on this PC, as the container was made; None = named, not open.
    made: BTreeMap<u16, Option<u16>>,
    /// The ports something listens on inside; None = it couldn't be asked.
    listens: Option<BTreeSet<u16>>,
}

/// `podman inspect` of one container: is it running, and its TCP ports.
fn inspected(text: &str) -> Option<Look> {
    let all: Value = serde_json::from_str(text).ok()?;
    let one = all.get(0)?;
    let mut made = BTreeMap::new();
    for (name, hosts) in one["NetworkSettings"]["Ports"].as_object().into_iter().flatten() {
        let Some(port) = name.strip_suffix("/tcp").and_then(|n| n.parse().ok()) else { continue };
        made.insert(port, hosts[0]["HostPort"].as_str().and_then(|n| n.parse().ok()).filter(|n| *n != 0));
    }
    Some(Look { running: one["State"]["Running"] == true, made, listens: None })
}

/// The listening ports in `/proc/net/tcp` and `/proc/net/tcp6` (state `0A`).
fn listening(text: &str) -> BTreeSet<u16> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (_, port) = fields.get(1)?.rsplit_once(':')?;
            (*fields.get(3)? == "0A").then(|| u16::from_str_radix(port, 16).ok()).flatten()
        })
        .collect()
}

/// `podman <args>` in the machine that has the container `id`.
fn podman(id: &str, args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    vm::podman_quiet_output(&vm::machine_with(id), &args).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// Ask the container (blocking). A sleeping machine stays asleep.
fn look_at(id: &str) -> Result<Look, String> {
    let mut look = inspected(&podman(id, &["inspect", "--type", "container", id])?).ok_or("Podman's answer about this container was unreadable.")?;
    if look.running {
        // An image without `cat` can't answer: its named ports still show.
        look.listens = podman(id, &["exec", id, "cat", "/proc/net/tcp", "/proc/net/tcp6"]).ok().map(|text| listening(&text));
    }
    Ok(look)
}

/// The helper's name. It starts as Ducky's own boxes do: no row, and no reason to keep an idle
/// VM up.
fn helper_name(id: &str) -> Result<String, String> {
    let short: String = id.chars().take(12).collect();
    if short.is_empty() || !short.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(format!("{id:?} is not a container's id."));
    }
    Ok(format!("ducky-box-port-{short}"))
}

/// The helper's `podman` words: in the network of `id` and nothing else, with no folder, no
/// right and no root. Its processes too (`--pid`): without that it outlives its target and,
/// after a restart, holds the old network. `--rm`: a target with a helper can't be removed.
fn helper_args(name: &str, id: &str, image: &str) -> Vec<String> {
    let target = format!("container:{id}");
    [
        "run", "-d", "--rm", "--replace", "--name", name, "--label", "ducky.box=1", "--label", "ducky.helper=port", "--pull=never", "--network", &target, "--pid", &target, "--read-only",
        "--log-driver", "none", "--user", "65534:65534", "--cap-drop", "all", "--security-opt", "no-new-privileges", image, "sleep", "infinity",
    ]
    .map(String::from)
    .to_vec()
}

/// The running helper of the container `id`, started when there is none (blocking).
fn ensure_helper(id: &str, podman: &dyn Fn(&[&str]) -> Result<String, String>) -> Result<String, String> {
    let name = helper_name(id)?;
    if podman(&["inspect", "--type", "container", &name]).ok().and_then(|text| inspected(&text)).is_some_and(|look| look.running) {
        return Ok(name);
    }
    let image = vm::image::box_image();
    podman(&["image", "exists", &image]).map_err(|why| format!("Ducky's own Linux image, which opens the port, isn't ready: {why}"))?;
    let args = helper_args(&name, id, &image);
    podman(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    Ok(name)
}

/// One connection to a port inside the helper's network.
struct Exec {
    machine: vm::Machine,
    helper: String,
}

impl Exec {
    fn args(&self, port: u16) -> Vec<String> {
        relay::connect_args(&self.helper, port)
    }
}

impl Spawner for Exec {
    fn open(&self, port: u16) -> Opening {
        let (machine, args) = (self.machine.clone(), self.args(port));
        Box::pin(async move { relay::podman_pipe(&machine, &args) })
    }
}

/// The way into a container by its id, made ready (it may block).
type WayIn = Arc<dyn Fn(&str) -> Result<Arc<dyn Spawner>, String> + Send + Sync>;

fn helper_way() -> WayIn {
    Arc::new(|id: &str| -> Result<Arc<dyn Spawner>, String> { Ok(Arc::new(Exec { machine: vm::machine_with(id), helper: ensure_helper(id, &|args| podman(id, args))? })) })
}

/// A port opened after its container was made.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Saved {
    chat: String,
    /// The container's name: it stays when compose makes the container again, the id doesn't.
    container: String,
    port: u16,
    /// The port on this PC it opens on when that is free.
    pc: u16,
    /// `tab` or `agent`.
    how: String,
    /// While it is open: the container's id and when that started.
    on: Option<(String, u64)>,
    /// Why it opens on another number than `pc` now.
    note: Option<String>,
    /// The last try to open it again failed then.
    failed: Option<Instant>,
}

impl Saved {
    fn is(&self, row: &Row, port: u16) -> bool {
        self.chat == row.owner_chat && self.container == row.name && self.port == port
    }
}

/// The remembered ports and their listeners on this PC's loopback.
struct Ports {
    file: PathBuf,
    relays: Arc<Relays>,
    /// None = not read yet.
    saved: Mutex<Option<Vec<Saved>>>,
    /// One open or close at a time, so two clicks never make two helpers.
    turn: tokio::sync::Mutex<()>,
}

/// A failed reopening is tried again after this.
const TRY_AGAIN: Duration = Duration::from_secs(60);

static PORTS: LazyLock<Ports> = LazyLock::new(|| Ports::new(crate::app_data_dir().join("sandbox-open-ports.json")));

#[allow(clippy::disallowed_methods)] // one small file, read once in a run
fn read_saved(file: &Path) -> Vec<Saved> {
    let kept: Value = std::fs::read_to_string(file).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    let text = |one: &Value, key: &str| one[key].as_str().map(String::from);
    let number = |one: &Value, key: &str| one[key].as_u64().and_then(|n| u16::try_from(n).ok()).filter(|n| *n > 0);
    kept["ports"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|one| {
            Some(Saved { chat: text(one, "chat")?, container: text(one, "container")?, port: number(one, "port")?, pc: number(one, "pc_port")?, how: text(one, "how")?, on: None, note: None, failed: None })
        })
        .collect()
}

/// A temp file beside it, then a rename.
#[allow(clippy::disallowed_methods)] // one small file, on a click only
fn write_saved(file: &Path, list: &[Saved]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let ports: Vec<Value> = list.iter().map(|s| json!({"chat": s.chat, "container": s.container, "port": s.port, "pc_port": s.pc, "how": s.how})).collect();
    let part = file.with_extension("json.tmp");
    std::fs::write(&part, json!({"v": 1, "ports": ports}).to_string())?;
    std::fs::rename(&part, file)
}

impl Ports {
    fn new(file: PathBuf) -> Ports {
        // These forwards never close for being idle: the person opened them.
        Ports { file, relays: Relays::new(Duration::from_secs(10 * 365 * 24 * 3600)), saved: Mutex::default(), turn: tokio::sync::Mutex::default() }
    }

    fn with<T>(&self, work: impl FnOnce(&mut Vec<Saved>) -> T) -> T {
        work(held(&self.saved).get_or_insert_with(|| read_saved(&self.file)))
    }

    fn save(&self) {
        // A port that can't be remembered is open all the same.
        if let Err(error) = self.with(|list| write_saved(&self.file, list)) {
            eprintln!("sandbox ports: could not be saved: {error}");
        }
    }

    /// `port` of `row` on this PC's loopback; asking again answers the same one.
    async fn publish(&self, row: &Row, port: u16, how: &str, way: WayIn) -> Result<u16, String> {
        let _turn = self.turn.lock().await;
        self.open(row, port, how, way).await
    }

    async fn open(&self, row: &Row, port: u16, how: &str, way: WayIn) -> Result<u16, String> {
        let known = self.with(|list| list.iter().find(|s| s.is(row, port)).cloned());
        let on = Some((row.id.clone(), started(row)));
        if let Some(local) = self.relays.local(&row.id, port).filter(|_| known.as_ref().is_some_and(|k| k.on == on)) {
            return Ok(local);
        }
        if self.relays.local(&row.id, port).is_none() && self.relays.count(&row.id) >= relay::MAX_PER_CHAT {
            return Err(format!("{} already has {} opened ports; close one first.", service_of(row), relay::MAX_PER_CHAT));
        }
        let id = row.id.clone();
        let spawner = blocking(move || way(&id)).await?;
        let want = known.as_ref().map_or(0, |k| k.pc);
        let local = self.relays.open_at(&row.id, port, want, spawner).await?;
        let note = (want != 0 && want != local).then(|| format!("Port {want} of this PC is taken, so {port} opens on {local} for now."));
        match known {
            Some(_) => self.with(|list| {
                if let Some(s) = list.iter_mut().find(|s| s.is(row, port)) {
                    (s.on, s.note, s.failed) = (on, note, None);
                }
            }),
            None => {
                let new = Saved { chat: row.owner_chat.clone(), container: row.name.clone(), port, pc: local, how: how.into(), on, note, failed: None };
                self.with(|list| list.push(new));
                self.save();
            }
        }
        Ok(local)
    }

    /// Close `port` and forget it; `Some(true)` = it was the container's last one.
    async fn close(&self, row: &Row, port: u16) -> Option<bool> {
        let _turn = self.turn.lock().await;
        let gone = self.with(|list| {
            let before = list.len();
            list.retain(|s| !s.is(row, port));
            before != list.len()
        });
        self.relays.close_port(&row.id, port);
        if !gone {
            return None;
        }
        self.save();
        Some(self.relays.count(&row.id) == 0)
    }

    /// Close the ports of containers that no longer run, and open those of containers that run
    /// (again).
    async fn follow(&self, rows: &[Row], way: &WayIn) {
        let _turn = self.turn.lock().await;
        for one in self.with(|list| list.clone()) {
            let row = rows.iter().find(|row| one.is(row, one.port) && row.state == "running");
            let now = row.map(|row| (row.id.clone(), started(row)));
            if one.on.is_some() && one.on == now {
                continue;
            }
            // Only the restarted container's own listener stays: its helper is made again.
            if let Some((id, _)) = one.on.as_ref().filter(|(id, _)| !now.as_ref().is_some_and(|(new, _)| new == id)) {
                self.relays.free_port(id, one.port).await;
            }
            let set = |failed: Option<Instant>| {
                self.with(|list| {
                    if let Some(s) = list.iter_mut().find(|s| s.chat == one.chat && s.container == one.container && s.port == one.port) {
                        (s.on, s.note, s.failed) = (None, None, failed);
                    }
                });
            };
            let Some(row) = row else {
                set(None);
                continue;
            };
            if one.failed.is_some_and(|at| at.elapsed() < TRY_AGAIN) {
                continue;
            }
            if self.open(row, one.port, &one.how, Arc::clone(way)).await.is_err() {
                self.relays.close_port(&row.id, one.port);
                set(Some(Instant::now()));
            }
        }
    }

    /// The ports of `row` open now, with their port on this PC.
    fn opened(&self, row: &Row) -> BTreeMap<u16, (u16, Saved)> {
        self.with(|list| list.clone()).into_iter().filter(|s| s.is(row, s.port)).filter_map(|s| Some((s.port, (self.relays.local(&row.id, s.port)?, s)))).collect()
    }

    /// This PC's ports open for `chat`.
    fn of_chat(&self, chat: &str) -> Vec<u16> {
        self.with(|list| list.iter().filter(|s| s.chat == chat).filter_map(|s| self.relays.local(&s.on.as_ref()?.0, s.port)).collect())
    }

    fn forget_chat(&self, chat: &str) -> usize {
        let gone: Vec<Saved> = self.with(|list| {
            let (gone, kept) = std::mem::take(list).into_iter().partition(|s| s.chat == chat);
            *list = kept;
            gone
        });
        if !gone.is_empty() {
            self.save();
        }
        gone.iter().filter(|s| s.on.as_ref().is_some_and(|(id, _)| self.relays.close_port(id, s.port))).count()
    }
}

/// Follow the containers from now on: a remembered port opens and closes with its own. Reads
/// the listing Ducky already holds, so it wakes nothing. Called once at start and by each use.
pub fn follow_containers() {
    static ON: AtomicBool = AtomicBool::new(false);
    if ON.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(LOOK).await;
            if PORTS.with(|list| !list.is_empty()) {
                PORTS.follow(&running(), &helper_way()).await;
            }
        }
    });
}

/// The ports of this PC opened for `chat`'s containers after they were made.
pub fn open_ports(chat: &str) -> Vec<u16> {
    if chat.is_empty() { Vec::new() } else { PORTS.of_chat(chat) }
}

fn started(row: &Row) -> u64 {
    serde_json::from_str::<Value>(&row.detail).ok().and_then(|d| d["started"].as_u64()).unwrap_or(0)
}

fn detail(row: &Row, key: &str) -> String {
    serde_json::from_str::<Value>(&row.detail).ok().and_then(|d| d[key].as_str().map(String::from)).unwrap_or_default()
}

/// The service's own name, a lone container's as its chat gave it, else the container's.
fn service_of(row: &Row) -> String {
    [detail(row, "service"), detail(row, "given")].into_iter().find(|name| !name.is_empty()).unwrap_or_else(|| row.name.clone())
}

/// The service's link by name. It leads to the first port the container was made with
/// (`names.rs`), so only that one shows it.
fn name_of(row: &Row) -> Option<(u16, String)> {
    let first = serde_json::from_str::<Value>(&row.detail).ok().and_then(|d| d["ports"][0].as_u64()).and_then(|n| u16::try_from(n).ok())?;
    Some((first, names::name_for(&row.owner_chat, &detail(row, "project"), &service_of(row))?))
}

/// The whole list, as the Ports card shows it. `hint` stands under the port with a name
/// ([`names::browser_hint`]).
fn ports_answer(row: &Row, look: &Look, opened: &BTreeMap<u16, (u16, Saved)>, doors: &Doors, name: Option<&(u16, String)>, hint: Option<&str>) -> Value {
    let all: BTreeSet<u16> = look.made.keys().copied().chain(look.listens.iter().flatten().copied()).chain(opened.keys().copied()).collect();
    let ports: Vec<Value> = all
        .into_iter()
        .map(|port| {
            let key = (row.id.clone(), port);
            let made = look.made.get(&port).copied().flatten().filter(|_| look.running);
            let later = opened.get(&port).filter(|_| look.running && made.is_none());
            let named = name.filter(|(first, _)| made == Some(*first)).map(|(_, link)| link);
            json!({
                "port": port, "pc_port": made.or(later.map(|(pc, _)| *pc)), "how": made.map(|_| "create").or(later.map(|(_, s)| s.how.as_str())),
                "note": later.and_then(|(_, s)| s.note.as_deref()).or(named.and(hint)),
                "listening": look.listens.as_ref().map(|l| l.contains(&port)),
                "name": named, "asked": doors.asked(&key), "lan": doors.shown(&key),
            })
        })
        .collect();
    json!({"ok": true, "service": service_of(row), "running": look.running, "ports": ports})
}

/// The containers as last listed. No engine call.
fn listed() -> Vec<Row> {
    inventory::shared().and_then(|inv| inv.snapshot("service")).map(|snap| snap.rows).unwrap_or_default().into_iter().filter(|row| !rows::ducky_own(row)).collect()
}

/// The containers a current listing says run. An engine that sleeps or can't be read has none.
fn running() -> Vec<Row> {
    inventory::shared().and_then(|inv| inv.snapshot("service")).filter(|snap| snap.live).map(|snap| snap.rows).unwrap_or_default().into_iter().filter(|row| row.state == "running" && !rows::ducky_own(row)).collect()
}

/// Why `port` can't be opened: nothing listens there. A container that couldn't be asked passes.
fn not_listening(row: &Row, look: &Look, port: u16) -> Option<Value> {
    let listens = look.listens.as_ref().filter(|listens| !listens.contains(&port))?;
    let ports: Vec<String> = listens.iter().map(u16::to_string).collect();
    let service = service_of(row);
    let (error, fix) = if ports.is_empty() {
        (format!("Nothing in {service} listens on a port, so {port} was not opened."), "Start the server in it first.")
    } else {
        (format!("{service} listens on {}, not on {port}; nothing was opened.", ports.join(", ")), "Open one of those ports.")
    };
    Some(refusal("not_listening", error, Some(fix)))
}

/// `port` of a running `row` on this PC: the one it was made with, else one opened now.
async fn open_here(row: &Row, port: u16, how: &str) -> Result<u16, Value> {
    let id = row.id.clone();
    let look = blocking(move || look_at(&id)).await.map_err(|error| refusal("unavailable", error, None))?;
    if !look.running {
        return Err(refusal("not_running", format!("{} isn't running; nothing was opened.", service_of(row)), Some("Start it first.")));
    }
    if let Some(pc) = look.made.get(&port).copied().flatten() {
        return Ok(pc);
    }
    if let Some(no) = not_listening(row, &look, port) {
        return Err(no);
    }
    let pc = PORTS.publish(row, port, how, helper_way()).await.map_err(|error| refusal("unavailable", error, None))?;
    follow_containers();
    Ok(pc)
}

/// The person's Close: the port and what the home network reached through it.
async fn close_here(row: &Row, port: u16) -> Result<(), Value> {
    let Some(last) = PORTS.close(row, port).await else {
        return Err(refusal("not_open", format!("Port {port} of {} wasn't opened here, so it can't be closed here.", service_of(row)), Some("A port set when the container was made goes only with a new container.")));
    };
    DOORS.close(&(row.id.clone(), port));
    if last {
        let (id, helper) = (row.id.clone(), helper_name(&row.id));
        // Best effort: a helper left behind ends with its container.
        let _ = blocking(move || podman(&id, &["rm", "--force", "--time", "0", &helper?])).await;
    }
    Ok(())
}

/// While the container runs and this PC stays on `net`.
fn while_running_on(id: String, net: Net) -> Still {
    Arc::new(move |looks| {
        local_ip() == Some(net.ip)
            && listed().iter().any(|row| row.id == id && row.state == "running")
            && (looks % ASK_PODMAN != 0 || podman(&id, &["inspect", "--type", "container", &id]).ok().and_then(|text| inspected(&text)).is_some_and(|look| look.running))
            && (looks % ASK_NETWORK != 0 || home_network().is_ok_and(|now| now == net && usable(&now).is_ok()))
    })
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| Err(error.to_string()))
}

/// The person's click: `port` of `row` to the home network.
async fn open_to_home(row: &Row, port: u16) -> Result<(), Value> {
    let id = row.id.clone();
    let look = blocking(move || look_at(&id)).await.map_err(|error| refusal("unavailable", error, None))?;
    let here = look.made.get(&port).copied().flatten().or_else(|| PORTS.opened(row).get(&port).map(|(pc, _)| *pc));
    let Some(to) = here.filter(|_| look.running) else {
        return Err(refusal("not_open", format!("Port {port} of {} isn't open on this PC; nothing was opened.", service_of(row)), Some("Open it on this PC first.")));
    };
    let net = blocking(home_network).await.map_err(|error| refusal("no_network", error, None))?;
    let fix = net.public.then_some("At home, set this network to private in Windows' network settings, then try again.");
    let still = while_running_on(row.id.clone(), net.clone());
    DOORS.share((row.id.clone(), port), &row.owner_chat, to, &net, LASTS, still).await.map_err(|error| refusal("refused", error, fix))
}

/// A click as (action, row, port): the Ports card's own call, or the Networks page's
/// `sandbox_service_publish` with `row_ids: [row, port]`.
fn click(name: &str, args: &Fields) -> Option<(String, String, u16)> {
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let number = |value: Option<&Value>| {
        let port = value.and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()));
        port.and_then(|port| u16::try_from(port).ok()).unwrap_or(0)
    };
    match name {
        "sandbox_open_port" => Some((text(args.get("action")), text(args.get("row_id")), number(args.get("port")))),
        "sandbox_service_publish" => {
            let ids = args.get("row_ids").and_then(Value::as_array);
            let one = |n: usize| ids.and_then(|ids| ids.get(n));
            Some(("open".into(), text(one(0)), number(one(1))))
        }
        _ => None,
    }
}

/// The tab's calls; `name` is the panel method. Every action answers the whole list.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    let Some((action, row_id, port)) = click(name, &args) else {
        return unsupported(name);
    };
    if let Some(later) = platform_notice::later_here("publish") {
        return later;
    }
    follow_containers();
    let Some(row) = listed().into_iter().find(|row| row.id == row_id && !row_id.starts_with('-')) else {
        return refusal("not_found", format!("No container '{row_id}' in the Sandbox tab; nothing was opened."), None);
    };
    if port == 0 && action != "list" {
        return refusal("invalid", "Name the container's port, 1 to 65535.".into(), None);
    }
    let done = match action.as_str() {
        "list" => Ok(()),
        "open" => open_here(&row, port, "tab").await.map(drop),
        "close" => close_here(&row, port).await,
        "lan_open" => open_to_home(&row, port).await,
        "lan_close" => {
            DOORS.close(&(row.id.clone(), port));
            Ok(())
        }
        _ => return refusal("invalid", format!("'{action}' is not list, open, close, lan_open or lan_close."), None),
    };
    if let Err(no) = done {
        return no;
    }
    let id = row.id.clone();
    match blocking(move || look_at(&id).map(|look| (look, names::browser_hint()))).await {
        Ok((look, hint)) => {
            let name = name_of(&row);
            ports_answer(&row, &look, &PORTS.opened(&row), &DOORS, name.as_ref(), hint)
        }
        Err(error) => refusal("unavailable", error, None),
    }
}

/// An agent's call; `who` says which chat asks. `{name, port}`: that port of its own container
/// on this PC. `{action: "lan", name, port}`: it asks the person for the home network.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = platform_notice::later_here("publish") {
        return later;
    }
    let rows = listed();
    let (row, port) = match own_port(&args, &who, &rows) {
        Ok(found) => found,
        Err(no) => return no,
    };
    if args["action"] == "lan" {
        return agent_asks(row, port, &DOORS);
    }
    let pc = match open_here(row, port, "agent").await {
        Ok(pc) => pc,
        Err(no) => return no,
    };
    let note = PORTS.opened(row).remove(&port).and_then(|(_, saved)| saved.note);
    let name = name_of(row).filter(|(first, _)| *first == pc).map(|(_, link)| link);
    let mut out = json!({"ok": true, "service": service_of(row), "port": port, "pc_port": pc, "url": format!("http://127.0.0.1:{pc}"), "name": name});
    if let Some(note) = note {
        out["note"] = note.into();
    }
    out
}

/// The asking chat's own container and the port it names.
fn own_port<'a>(args: &Value, who: &Value, rows: &'a [Row]) -> Result<(&'a Row, u16), Value> {
    let chat = who["conv_id"].as_str().map(str::trim).unwrap_or_default();
    let wanted = args["name"].as_str().map(str::trim).unwrap_or_default();
    let mine = |row: &&Row| !chat.is_empty() && !wanted.is_empty() && row.owner_chat == chat;
    // The container's own name first: two stacks of a chat can both have a `web`.
    let found = rows.iter().filter(mine).find(|row| row.name == wanted).or_else(|| rows.iter().filter(mine).find(|row| service_of(row) == wanted));
    let row = found.ok_or_else(|| refusal("not_found", format!("This chat has no container '{wanted}'."), None))?;
    let port = args["port"].as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port > 0);
    Ok((row, port.ok_or_else(|| refusal("invalid", "Name the container's port, 1 to 65535.".into(), None))?))
}

/// An agent can only ask for the home network; the card shows that it did.
fn agent_asks(row: &Row, port: u16, doors: &Doors) -> Value {
    let name = name_of(row).map(|(_, link)| link);
    let key = (row.id.clone(), port);
    let lan = doors.shown(&key);
    if !lan.is_null() {
        return json!({"ok": true, "service": service_of(row), "port": port, "name": name, "lan": lan});
    }
    doors.ask(key, &row.owner_chat);
    let mut out = refusal("needs_person", ONLY_YOU.into(), None);
    out["needs"] = "person".into();
    out["service"] = service_of(row).into();
    out["port"] = port.into();
    out["name"] = name.into();
    out
}

/// The chat's sandbox was cleared: its opened ports close and are forgotten.
pub fn close_chat(conv_id: &str) -> usize {
    if conv_id.is_empty() { 0 } else { DOORS.close_chat(conv_id) + PORTS.forget_chat(conv_id) }
}

/// Every opened port closes with the backend; those on this PC open again with the next one.
pub fn close_all() -> usize {
    DOORS.close_chat("") + PORTS.relays.close("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const HERE: Ipv4Addr = Ipv4Addr::LOCALHOST;

    fn net(ip: [u8; 4], public: bool) -> Net {
        Net { ip: ip.into(), id: "home".into(), public }
    }

    fn always() -> Still {
        Arc::new(|_| true)
    }

    fn row(chat: &str) -> Row {
        let detail = json!({"service": "web", "project": "shop"}).to_string();
        Row { id: "4f1c".into(), kind: "service".into(), name: "shop-web-1".into(), owner_chat: chat.into(), state: "running".into(), detail }
    }

    fn key() -> Key {
        ("4f1c".into(), 80)
    }

    /// A service on this PC's loopback that sends back what it gets.
    async fn echo() -> u16 {
        let listener = TcpListener::bind((HERE, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut read, mut write) = socket.split();
                    let _ = tokio::io::copy(&mut read, &mut write).await;
                });
            }
        });
        port
    }

    fn port_of(shown: &Value) -> u16 {
        shown["url"].as_str().unwrap().rsplit(':').next().unwrap().parse().unwrap()
    }

    async fn closed(doors: &Doors) -> bool {
        for _ in 0..100 {
            if doors.shown(&key()).is_null() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn it_closes_after_its_time() {
        let (doors, to) = (Doors::default(), echo().await);
        doors.open_on(key(), "chat", to, HERE, Duration::from_millis(800), Duration::from_millis(20), always()).await.unwrap();
        let port = port_of(&doors.shown(&key()));
        assert_ne!(port, to, "the service holds its own port on this address");
        let mut phone = TcpStream::connect((HERE, port)).await.unwrap();
        phone.write_all(b"hello").await.unwrap();
        let mut got = [0u8; 5];
        phone.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
        assert!(closed(&doors).await);
        assert!(!matches!(phone.read(&mut got).await, Ok(n) if n > 0), "a live connection ends with it");
        assert!(TcpStream::connect((HERE, port)).await.is_err());
    }

    #[tokio::test]
    async fn it_closes_when_the_container_or_the_network_is_gone() {
        let (doors, to) = (Doors::default(), echo().await);
        let still: Still = Arc::new(|looks| looks < 3);
        doors.open_on(key(), "chat", to, HERE, LASTS, Duration::from_millis(10), still).await.unwrap();
        assert!(closed(&doors).await);
    }

    #[tokio::test]
    async fn a_public_network_is_refused() {
        let doors = Doors::default();
        let no = doors.share(key(), "chat", 8080, &net([192, 168, 1, 20], true), LASTS, always()).await.unwrap_err();
        assert_eq!(no, PUBLIC);
        assert!(doors.share(key(), "chat", 8080, &net([8, 8, 8, 8], false), LASTS, always()).await.is_err());
        assert!(doors.shown(&key()).is_null());
        assert!(usable(&net([192, 168, 1, 20], false)).is_ok());
    }

    #[test]
    fn windows_words_for_a_network_are_read_and_an_unknown_one_is_refused() {
        let ip = Ipv4Addr::new(192, 168, 1, 20);
        assert!(windows_net(ip, "Public|{a}|Cafe\r\n").unwrap().public);
        assert_eq!(windows_net(ip, "Private|{b}|Home\r\n"), Ok(Net { ip, id: "{b}|Home".into(), public: false }));
        assert!(windows_net(ip, "").is_err() && windows_net(ip, "||").is_err());
    }

    #[test]
    fn linux_names_a_network_by_its_router() {
        let routes = "Iface\tDestination\tGateway \tFlags\nwlan0\t0001A8C0\t00000000\t0001\nwlan0\t00000000\t0101A8C0\t0003\n";
        assert_eq!(linux_router(routes).as_deref(), Some("wlan0 0101A8C0"));
        assert_eq!(linux_router("Iface\tDestination\tGateway\n"), None);
    }

    #[test]
    fn a_mac_names_a_network_by_its_router() {
        let home = "   route to: default\ndestination: default\n       mask: default\n    gateway: 192.168.1.1\n  interface: en0\n      flags: <UP,GATEWAY,DONE,STATIC,PRCLONING,GLOBAL>\n recvpipe  sendpipe  ssthresh  rtt,msec    rttvar  hopcount      mtu     expire\n       0         0         0         0         0         0      1500         0 \n";
        assert_eq!(mac_router(home).as_deref(), Some("en0 192.168.1.1"));
        // A VPN that takes all traffic, a gateway that is no address, and no network at all.
        assert_eq!(mac_router("   route to: default\ndestination: default\n  interface: utun4\n      flags: <UP,DONE,CLONING,STATIC,GLOBAL>\n"), None);
        assert_eq!(mac_router("    gateway: link#6\n  interface: en0\n"), None);
        assert_eq!(mac_router(""), None);
    }

    #[test]
    fn an_agent_can_not_open_it() {
        let doors = Doors::default();
        let out = agent_asks(&row("chat"), 80, &doors);
        assert_eq!((&out["ok"], &out["needs"], &out["service"], &out["port"]), (&json!(false), &json!("person"), &json!("web"), &json!(80)));
        assert!(out.get("name").is_some(), "{out}");
        assert!(doors.shown(&key()).is_null() && doors.asked(&key()), "asked, not opened");
    }

    #[test]
    fn another_chats_service_is_refused() {
        let rows = [row("chat")];
        let ask = json!({"name": "web", "port": 80});
        assert_eq!(own_port(&ask, &json!({"conv_id": "chat"}), &rows), Ok((&rows[0], 80)));
        for who in [json!({"conv_id": "other"}), json!({})] {
            assert_eq!(own_port(&ask, &who, &rows).unwrap_err()["code"], "not_found");
        }
        assert_eq!(own_port(&json!({"name": "shop-web-1", "port": 70_000}), &json!({"conv_id": "chat"}), &rows).unwrap_err()["code"], "invalid");
    }

    #[test]
    fn a_port_nothing_listens_on_is_refused_with_the_open_ones() {
        let look = Look { running: true, made: BTreeMap::new(), listens: Some(BTreeSet::from([8080, 9090])) };
        let no = not_listening(&row("chat"), &look, 80).unwrap();
        assert_eq!(no["error"], "web listens on 8080, 9090, not on 80; nothing was opened.");
        assert!(not_listening(&row("chat"), &look, 8080).is_none());
        assert!(not_listening(&row("chat"), &Look { listens: Some(BTreeSet::new()), ..Look::default() }, 80).unwrap()["error"].as_str().unwrap().starts_with("Nothing in web listens"));
        assert!(not_listening(&row("chat"), &Look::default(), 80).is_none(), "an image without `cat` can't say");
    }

    #[test]
    fn the_helper_joins_only_its_target() {
        let args = helper_args("ducky-box-port-4f1c", "4f1c", "ducky-box:1");
        for flag in ["--network", "--pid"] {
            let at: Vec<usize> = args.iter().enumerate().filter(|(_, arg)| *arg == flag).map(|(i, _)| i).collect();
            assert_eq!(at.len(), 1, "{flag}");
            assert_eq!(args[at[0] + 1], "container:4f1c");
        }
        assert!(!args.iter().any(|arg| arg.contains("host")), "{args:?}");
        assert_eq!(Exec { machine: vm::Machine::Shared, helper: "h".into() }.args(8080), relay::connect_args("h", 8080));
        for bad in ["", "-v", "a b", "../x"] {
            assert!(helper_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_helper_has_no_mounts_or_rights() {
        let args = helper_args("h", "4f1c", "ducky-box:1");
        for never in ["-v", "--volume", "--mount", "--privileged", "--cap-add", "--device", "-p", "--publish", "--userns"] {
            assert!(!args.iter().any(|arg| arg == never || arg.starts_with(&format!("{never}="))), "{never}");
        }
        for pair in [["--cap-drop", "all"], ["--security-opt", "no-new-privileges"], ["--user", "65534:65534"]] {
            assert!(args.windows(2).any(|two| two == pair), "{pair:?}");
        }
        assert!(args.contains(&"--read-only".to_string()) && args.contains(&"--rm".to_string()));
    }

    #[test]
    fn a_running_helper_is_used_again() {
        let ran = Mutex::new(Vec::new());
        let up = std::cell::Cell::new(false);
        let podman = |args: &[&str]| -> Result<String, String> {
            held(&ran).push(args[0].to_string());
            match args[0] {
                "inspect" if !up.get() => Err("no such container".into()),
                "inspect" => Ok(json!([{"State": {"Running": true}}]).to_string()),
                "run" => {
                    up.set(true);
                    Ok(String::new())
                }
                _ => Ok(String::new()),
            }
        };
        assert_eq!(ensure_helper("4f1c", &podman).as_deref(), Ok("ducky-box-port-4f1c"));
        assert!(ensure_helper("4f1c", &podman).is_ok());
        assert_eq!(*held(&ran), ["inspect", "image", "run", "inspect"]);
    }

    /// A store in its own folder.
    fn ports() -> Ports {
        Ports::new(std::env::temp_dir().join(format!("ducky-ports-{}", crate::api::uuid4())).join("ports.json"))
    }

    fn straight() -> WayIn {
        Arc::new(|_: &str| -> Result<Arc<dyn Spawner>, String> { Ok(relay::tests::straight()) })
    }

    async fn says_hello(port: u16) -> bool {
        let Ok(mut socket) = TcpStream::connect((HERE, port)).await else { return false };
        let mut got = [0u8; 5];
        socket.write_all(b"hello").await.is_ok() && socket.read_exact(&mut got).await.is_ok() && &got == b"hello"
    }

    #[tokio::test]
    async fn asking_twice_gives_one_port() {
        let (ports, inside) = (ports(), echo().await);
        let first = ports.publish(&row("chat"), inside, "tab", straight()).await.unwrap();
        assert!(says_hello(first).await);
        assert_eq!(ports.publish(&row("chat"), inside, "agent", straight()).await, Ok(first));
        assert_eq!(ports.of_chat("chat"), [first]);
        assert!(ports.of_chat("other").is_empty());
        assert_eq!(ports.opened(&row("chat"))[&inside].1.how, "tab");
    }

    #[tokio::test]
    async fn a_stopped_container_closes_its_port() {
        let (ports, inside) = (ports(), echo().await);
        let pc = ports.publish(&row("chat"), inside, "tab", straight()).await.unwrap();
        ports.follow(&[row("chat")], &straight()).await;
        assert!(says_hello(pc).await, "it stays while the container runs");
        ports.follow(&[Row { state: "exited".into(), ..row("chat") }], &straight()).await;
        assert!(ports.of_chat("chat").is_empty() && !says_hello(pc).await);
    }

    #[tokio::test]
    async fn a_start_opens_the_same_port_again() {
        let (first, inside) = (ports(), echo().await);
        let pc = first.publish(&row("chat"), inside, "tab", straight()).await.unwrap();
        first.follow(&[], &straight()).await;
        // Made again by compose: another id, the same name.
        first.follow(&[Row { id: "77aa".into(), ..row("chat") }], &straight()).await;
        assert_eq!(first.of_chat("chat"), [pc]);
        // And made again between two looks.
        first.follow(&[Row { id: "88bb".into(), ..row("chat") }], &straight()).await;
        assert_eq!(first.of_chat("chat"), [pc]);
        first.relays.close("");
        // And in the next run of Ducky.
        let next = Ports::new(first.file.clone());
        assert!(next.of_chat("chat").is_empty());
        for _ in 0..50 {
            if !says_hello(pc).await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        next.follow(&[row("chat")], &straight()).await;
        assert_eq!(next.of_chat("chat"), [pc]);
        assert!(says_hello(pc).await);
        // Closed by the person: forgotten.
        assert_eq!(next.close(&row("chat"), inside).await, Some(true));
        next.follow(&[row("chat")], &straight()).await;
        assert!(next.of_chat("chat").is_empty() && read_saved(&next.file).is_empty());
    }

    #[tokio::test]
    async fn a_taken_port_is_named() {
        let (ports, inside) = (ports(), echo().await);
        let pc = ports.publish(&row("chat"), inside, "tab", straight()).await.unwrap();
        ports.follow(&[], &straight()).await;
        let mut other = Err(std::io::ErrorKind::AddrInUse.into());
        for _ in 0..50 {
            other = TcpListener::bind((HERE, pc)).await;
            if other.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _other = other.expect("another program takes the port");
        ports.follow(&[row("chat")], &straight()).await;
        let (now, saved) = ports.opened(&row("chat")).remove(&inside).unwrap();
        assert!(now != pc && says_hello(now).await);
        assert_eq!(saved.note.unwrap(), format!("Port {pc} of this PC is taken, so {inside} opens on {now} for now."));
        assert_eq!(saved.pc, pc, "the next start tries the old one again");
    }

    #[tokio::test]
    async fn a_restarted_container_gets_its_way_in_made_again() {
        let (ports, inside) = (ports(), echo().await);
        let made = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&made);
        let way: WayIn = Arc::new(move |_: &str| -> Result<Arc<dyn Spawner>, String> {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(relay::tests::straight())
        });
        let pc = ports.publish(&row("chat"), inside, "tab", Arc::clone(&way)).await.unwrap();
        ports.follow(&[row("chat")], &way).await;
        assert_eq!(made.load(Ordering::SeqCst), 1);
        let again = Row { detail: json!({"service": "web", "project": "shop", "started": 7}).to_string(), ..row("chat") };
        ports.follow(&[again], &way).await;
        assert_eq!((made.load(Ordering::SeqCst), ports.of_chat("chat")), (2, vec![pc]));
    }

    #[tokio::test]
    async fn the_listener_is_loopback_only() {
        let (ports, inside) = (ports(), echo().await);
        let pc = ports.publish(&row("chat"), inside, "tab", straight()).await.unwrap();
        assert!(relay::answered(HERE, pc).await);
        if let Some(ip) = local_ip().filter(|ip| !ip.is_loopback()) {
            assert!(!relay::answered(ip, pc).await, "{ip}:{pc} answers");
        }
    }

    #[tokio::test]
    async fn a_cleared_chat_forgets_its_ports() {
        let (ports, inside) = (ports(), echo().await);
        ports.publish(&row("chat"), inside, "tab", straight()).await.unwrap();
        assert_eq!((ports.forget_chat("other"), ports.forget_chat("chat")), (0, 1));
        assert!(ports.of_chat("chat").is_empty() && read_saved(&ports.file).is_empty());
    }

    #[test]
    fn both_pages_clicks_are_read() {
        let fields = |value: Value| value.as_object().unwrap().clone();
        let card = click("sandbox_open_port", &fields(json!({"action": "close", "row_id": "4f1c", "port": 80})));
        assert_eq!(card, Some(("close".into(), "4f1c".into(), 80)));
        let networks = click("sandbox_service_publish", &fields(json!({"row_ids": ["4f1c", "8080"], "generation": 3})));
        assert_eq!(networks, Some(("open".into(), "4f1c".into(), 8080)));
        assert_eq!(click("sandbox_other", &Fields::new()), None);
    }

    #[tokio::test]
    async fn a_cleared_chat_closes_only_its_own() {
        let (doors, to) = (Doors::default(), echo().await);
        doors.open_on(key(), "chat", to, HERE, LASTS, LOOK, always()).await.unwrap();
        doors.ask(("9a".into(), 80), "chat");
        assert_eq!(doors.close_chat("other"), 0);
        assert!(!doors.shown(&key()).is_null());
        assert_eq!(doors.close_chat("chat"), 1);
        assert!(doors.shown(&key()).is_null() && !doors.asked(&("9a".into(), 80)));
    }

    #[tokio::test]
    async fn asking_again_keeps_the_open_one() {
        let (doors, to) = (Doors::default(), echo().await);
        for _ in 0..2 {
            doors.open_on(key(), "chat", to, HERE, LASTS, LOOK, always()).await.unwrap();
        }
        let first = doors.shown(&key());
        doors.open_on(key(), "chat", to, HERE, LASTS, LOOK, always()).await.unwrap();
        assert_eq!(doors.shown(&key()), first);
    }

    #[test]
    fn the_list_holds_made_and_listening_ports() {
        let inspect = json!([{"State": {"Running": true}, "NetworkSettings": {"Ports": {
            "80/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8080"}], "443/tcp": null, "53/udp": [{"HostPort": "53"}],
        }}}]);
        let mut look = inspected(&inspect.to_string()).unwrap();
        assert_eq!(look.made, BTreeMap::from([(80, Some(8080)), (443, None)]));
        look.listens = Some(listening("  sl  local_address rem_address   st\n   0: 00000000:0050 00000000:0000 0A 0\n   1: 0100007F:0BB8 00000000:0000 0A 0\n   2: 0100007F:0050 0100007F:9999 01 0\n"));
        let later = Saved { chat: "chat".into(), container: "shop-web-1".into(), port: 9229, pc: 49213, how: "agent".into(), on: None, note: Some("taken".into()), failed: None };
        let opened = BTreeMap::from([(9229, (49300, later))]);
        let name = (8080, "http://web.shop.localhost".to_string());
        let out = ports_answer(&row("chat"), &look, &opened, &Doors::default(), Some(&name), None);
        let hinted = ports_answer(&row("chat"), &look, &opened, &Doors::default(), Some(&name), Some("not in Safari"));
        let notes: Vec<&Value> = hinted["ports"].as_array().unwrap().iter().map(|port| &port["note"]).collect();
        assert_eq!(notes, [&json!("not in Safari"), &Value::Null, &Value::Null, &json!("taken")], "only under the port with a name");
        assert_eq!(out["service"], "web");
        assert_eq!(out["ports"][3], json!({"port": 9229, "pc_port": 49300, "how": "agent", "note": "taken", "listening": false, "name": null, "asked": false, "lan": null}));
        assert_eq!(out["ports"][0], json!({"port": 80, "pc_port": 8080, "how": "create", "note": null, "listening": true, "name": "http://web.shop.localhost", "asked": false, "lan": null}));
        assert_eq!(out["ports"][1]["listening"], false);
        assert_eq!((&out["ports"][2]["port"], &out["ports"][2]["pc_port"], &out["ports"][2]["listening"]), (&json!(3000), &Value::Null, &json!(true)));
    }

    #[test]
    fn only_the_home_network_is_let_in() {
        assert!(from_home([192, 168, 1, 7].into()) && from_home([10, 0, 0, 4].into()));
        assert!(!from_home([8, 8, 8, 8].into()) && !from_home(IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)));
    }
}
