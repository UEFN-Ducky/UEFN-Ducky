//! Shared networks (S7.7): sandboxes stay apart unless a chat joins a network on purpose.
//! `sandbox_network_join(name)` creates `ducky-net-<name>` in Ducky's Linux VM if missing
//! and connects each of this chat's running stack services, pods and VM boxes to it, each
//! reachable by its service name. Joining lets other sandboxes on the network reach these
//! services, so the tool asks first ([`allow_prompt`]) and status shows it.
//!
//! Who sits on which network lives in one backend [`Ledger`] file (all chats); the names a
//! chat joined live in its sandbox manifest (kind `network`), so a stack started later joins
//! them too ([`verified`]: `stacks` adds each to the stack's model as an external network).
//! A cleared chat leaves them all ([`leave_all`], from `teardown`).
//!
//! The person also makes networks by hand in the tab ([`tab`]): they say who may join, whether
//! the network has internet, and they alone delete it. Those, and the address range new
//! networks come from, are in the [`Book`] beside the ledger. Every network is Podman's own
//! bridge: no other driver and no driver options, so nothing ever sits on the home network.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{Commands, JobSpec, OperationKey, OwnerKey, VmError};
use crate::api::Api;
use crate::sandbox::inventory::Row;
use crate::sandbox::net_rules;
use crate::sandbox::panel::refusal;
use crate::sandbox::paths;

pub const MAX_NETWORKS: usize = 4;
pub const PREFIX: &str = "ducky-net-";
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
static LEDGER: Mutex<()> = Mutex::new(());

/// `^[a-z0-9][a-z0-9-]{0,30}$`.
pub fn net_name_ok(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if first_ok && rest_ok && name.len() <= 31 {
        Ok(())
    } else {
        Err(format!("Not a network name: {name:?}. Use 1-31 lowercase letters, digits or '-', starting with a letter or digit."))
    }
}

/// The Podman network behind a shared name.
pub fn network_id(name: &str) -> String {
    format!("{PREFIX}{name}")
}

/// The Allow card's text.
pub fn allow_prompt(name: &str) -> String {
    format!("Join the shared network {name}? Other sandboxes on it can reach this sandbox's services.")
}

/// One running container of this chat: a stack service, a pod or a VM box.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub container: String,
    /// The name other sandboxes reach it by (`http://<service>:<port>`).
    pub service: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seat {
    pub title: String,
    pub members: Vec<Member>,
}

/// network name → chat id → that chat's seat.
pub type Seats = BTreeMap<String, BTreeMap<String, Seat>>;

/// The ledger's file name in the sandboxes folder.
pub const LEDGER_FILE: &str = "networks.json";

/// No VM to ask: a leave still gives the seat back, and every podman step fails on its own.
pub struct NoVm;
impl Commands for NoVm {}

/// Every chat's seats, in one JSON file next to the sandboxes.
pub struct Ledger {
    pub path: PathBuf,
}

impl Ledger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The one ledger, beside `sandbox`: every chat's sandbox folder sits in `paths::root()`,
    /// where the Sandbox tab keeps it too (`paths::root().join(LEDGER_FILE)`).
    pub fn beside(sandbox: &Path) -> Self {
        Self::new(sandbox.parent().map_or_else(paths::root, Path::to_path_buf).join(LEDGER_FILE))
    }

    pub fn read(&self) -> Seats {
        std::fs::read_to_string(&self.path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    fn write(&self, seats: &Seats) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(seats).map_err(|e| e.to_string())?;
        let part = self.path.with_extension("json.part");
        std::fs::write(&part, text).and_then(|_| std::fs::rename(&part, &self.path)).map_err(|e| format!("Could not save the network list: {e}"))
    }

    /// Read, change and save under one lock: two chats joining at once both land.
    fn update<T>(&self, change: impl FnOnce(&mut Seats) -> Result<T, String>) -> Result<T, String> {
        let _held = LEDGER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut seats = self.read();
        let out = change(&mut seats)?;
        self.write(&seats)?;
        Ok(out)
    }
}

/// Who is asking: the chat, its title (`chat_title`) and its sandbox folder (the manifest).
pub struct Chat<'a> {
    pub owner: &'a OwnerKey,
    pub title: &'a str,
    pub sandbox: &'a Path,
}

fn podman<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, args: &[&str]) -> Result<i32, String> {
    podman_out(engine, owner, args).map(|(code, _)| code)
}

/// The exit code (0, or `exists`' answer) and what it printed.
fn podman_out<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, args: &[&str]) -> Result<(i32, String), String> {
    let job = JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout: STEP_TIMEOUT };
    // A key of its own per call: the engine answers a known key from memory, so a network left
    // and joined again was "there" and never made.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let op = OperationKey(format!("net-{}-{}", owner.chat, SEQ.fetch_add(1, Ordering::Relaxed)));
    match engine.run(&op, owner, &job) {
        Ok(out) if out.exit_code == 0 || args[1] == "exists" => Ok((out.exit_code, String::from_utf8_lossy(&out.stdout).into_owned())),
        Ok(out) => Err(format!("podman {} failed: {}", args[..2].join(" "), String::from_utf8_lossy(&out.stderr).trim())),
        Err(VmError::TimedOut { .. }) => Err(format!("podman {} timed out", args[..2].join(" "))),
        Err(error) => Err(error.to_string()),
    }
}

fn connect<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, net: &str, members: &[Member]) -> Result<(), String> {
    for m in members {
        podman(engine, owner, &["network", "connect", "--alias", &m.service, net, &m.container])?;
    }
    Ok(())
}

/// A service name already used on `name` by another chat.
fn clash(seats: &Seats, name: &str, chat: &str, members: &[Member]) -> Result<(), String> {
    let taken: Vec<&str> = seats.get(name).into_iter().flatten().filter(|(c, _)| *c != chat).flat_map(|(_, s)| s.members.iter().map(|m| m.service.as_str())).collect();
    match members.iter().find(|m| taken.contains(&m.service.as_str())) {
        Some(m) => Err(format!("Service name {} is already on {name}: rename one.", m.service)),
        None => Ok(()),
    }
}

/// A shared network is inside one machine: a chat with a machine of its own can't be on it.
fn may_share(machine: &super::Machine) -> Result<(), String> {
    match machine {
        super::Machine::Shared => Ok(()),
        super::Machine::Own(_) => Err("This sandbox has a Linux machine of its own, and a shared network reaches only the sandboxes in the shared machine. Nothing was joined.".into()),
    }
}

/// `sandbox_network_join(name)`: create the network if missing, connect `members` by service
/// name, remember the name in the manifest. Call only after the Allow card said yes.
pub fn join<E: Commands + ?Sized>(engine: &E, ledger: &Ledger, me: &Chat, name: &str, members: &[Member]) -> Result<Value, String> {
    net_name_ok(name)?;
    may_share(&engine.which())?;
    let chat = me.owner.chat.as_str();
    let seats = ledger.read();
    let mine = seats.iter().filter(|(_, chats)| chats.contains_key(chat)).count();
    if !seats.get(name).is_some_and(|c| c.contains_key(chat)) && mine >= MAX_NETWORKS {
        return Err(format!("This sandbox is already on {MAX_NETWORKS} networks: leave one first."));
    }
    clash(&seats, name, chat, members)?;
    let book = ledger.book()?;
    may_join(&book, chat, name, &net_rules::rules_for(chat)?)?;
    let net = network_id(name);
    make_network(engine, me.owner, &book, name, !seats.contains_key(name))?;
    let had: Vec<Member> = seats.get(name).and_then(|c| c.get(chat)).map(|s| s.members.clone()).unwrap_or_default();
    let fresh: Vec<Member> = members.iter().filter(|m| !had.contains(m)).cloned().collect();
    connect(engine, me.owner, &net, &fresh)?;
    ledger.update(|seats| {
        clash(seats, name, chat, &fresh)?;
        let seat = seats.entry(name.into()).or_default().entry(chat.into()).or_default();
        seat.title = me.title.into();
        seat.members.extend(fresh.iter().cloned());
        Ok(())
    })?;
    if had.is_empty() && !remembered(me.sandbox).iter().any(|n| n == name) {
        paths::record(me.sandbox, "network", json!({"action": "join", "name": name}));
    }
    Ok(json!({"ok": true, "network": name, "connected": fresh.iter().map(|m| &m.service).collect::<Vec<_>>()}))
}

/// `sandbox_network_leave(name)`: disconnect this chat's containers; the last chat out
/// removes the network.
pub fn leave<E: Commands + ?Sized>(engine: &E, ledger: &Ledger, me: &Chat, name: &str) -> Result<Value, String> {
    net_name_ok(name)?;
    let chat = me.owner.chat.as_str();
    let net = network_id(name);
    let seat = ledger.read().get(name).and_then(|c| c.get(chat)).cloned();
    for m in seat.iter().flat_map(|s| &s.members) {
        // ponytail: a container that already stopped has left on its own; keep going.
        let _ = podman(engine, me.owner, &["network", "disconnect", &net, &m.container]);
    }
    let last = ledger.update(|seats| {
        let Some(chats) = seats.get_mut(name) else { return Ok(false) };
        chats.remove(chat);
        let empty = chats.is_empty();
        if empty {
            seats.remove(name);
        }
        Ok(empty)
    })?;
    // The seat is gone: the manifest says so too, even when the network itself can't go.
    if remembered(me.sandbox).iter().any(|n| n == name) {
        paths::record(me.sandbox, "network", json!({"action": "leave", "name": name}));
    }
    // One the person made stays until they delete it.
    let last = last && !ledger.book()?.made.contains_key(name);
    if last {
        podman(engine, me.owner, &["network", "rm", &net])?;
    }
    Ok(json!({"ok": true, "network": name, "removed": last}))
}

/// Every network this chat is on by either record: its manifest or a seat.
fn on_networks(ledger: &Ledger, me: &Chat) -> Vec<String> {
    let mut names = remembered(me.sandbox);
    names.extend(ledger.read().into_iter().filter(|(_, c)| c.contains_key(&me.owner.chat)).map(|(n, _)| n));
    names.sort();
    names.dedup();
    names
}

/// The chat is on a shared network: a clear has seats to give back.
pub fn on_any(ledger: &Ledger, me: &Chat) -> bool {
    !on_networks(ledger, me).is_empty()
}

/// `clear`: leave every network this chat joined, the names it left. Each is tried: one that
/// fails (the VM can't remove the network) never keeps the chat's seat on the others.
pub fn leave_all<E: Commands + ?Sized>(engine: &E, ledger: &Ledger, me: &Chat) -> Result<Vec<String>, String> {
    let names = on_networks(ledger, me);
    let failed: Vec<String> = names.iter().filter_map(|name| leave(engine, ledger, me, name).err()).collect();
    match failed.first() {
        Some(first) => Err(first.clone()),
        None => Ok(names),
    }
}

/// The networks this sandbox joined and hasn't left, from its manifest. S7.6 adds each to a
/// stack's checked model as an external network (`network_id`).
pub fn remembered(sandbox: &Path) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for event in paths::events(sandbox).iter().filter(|e| e["kind"] == "network") {
        let Some(name) = event["name"].as_str() else { continue };
        names.retain(|n| n != name);
        if event["action"] == "join" {
            names.push(name.into());
        }
    }
    names
}

/// The shared networks this chat may name as external in a compose file (`check_compose`'s
/// `joined`): remembered in its own manifest AND seated in the ledger. Either record alone
/// (a copied manifest, a stale seat) is not membership.
pub fn verified(ledger: &Ledger, me: &Chat) -> Vec<String> {
    let seats = ledger.read();
    remembered(me.sandbox).into_iter().filter(|n| seats.get(n).is_some_and(|c| c.contains_key(&me.owner.chat))).collect()
}

/// `status.networks`: each joined name with the titles of the other chats on it.
pub fn status(ledger: &Ledger, chat: &str) -> Value {
    let rows: Vec<Value> = ledger
        .read()
        .iter()
        .filter(|(_, chats)| chats.contains_key(chat))
        .map(|(name, chats)| {
            let others: Vec<&str> = chats.iter().filter(|(c, _)| *c != chat).map(|(_, s)| s.title.as_str()).collect();
            let services: Vec<&str> = chats[chat].members.iter().map(|m| m.service.as_str()).collect();
            json!({"name": name, "network": network_id(name), "services": services, "other_chats": others})
        })
        .collect();
    Value::Array(rows)
}

// ── address ranges ───────────────────────────────────────────────────────────

/// An IPv4 range: `10.213.0.0/16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    base: u32,
    bits: u8,
}

impl fmt::Display for Range {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", Ipv4Addr::from(self.base), self.bits)
    }
}

impl Range {
    const fn of(a: u8, b: u8, c: u8, bits: u8) -> Range {
        Range { base: u32::from_be_bytes([a, b, c, 0]), bits }
    }

    /// `a.b.c.d/bits`, d and the rest of the host part zero.
    pub fn parse(text: &str) -> Option<Range> {
        let (ip, bits) = text.trim().split_once('/')?;
        let (ip, bits) = (ip.parse::<Ipv4Addr>().ok()?, bits.parse::<u8>().ok().filter(|b| *b <= 32)?);
        let range = Range { base: u32::from(ip), bits };
        (range.base & range.host_part() == 0).then_some(range)
    }

    fn host_part(&self) -> u32 {
        u32::MAX.checked_shr(self.bits.into()).unwrap_or(0)
    }

    fn last(&self) -> u32 {
        self.base | self.host_part()
    }

    pub fn overlaps(&self, other: &Range) -> bool {
        self.base <= other.last() && other.base <= self.last()
    }

    pub fn holds(&self, other: &Range) -> bool {
        self.base <= other.base && other.last() <= self.last()
    }

    /// The `n`th address (0 is the range's own).
    pub fn address(&self, n: u32) -> Ipv4Addr {
        Ipv4Addr::from(self.base + n)
    }

    /// Every range of `bits` in this one, in order.
    fn parts(self, bits: u8) -> impl Iterator<Item = Range> {
        let step = 1u64 << (32 - u32::from(bits));
        let count = if bits < self.bits { 0 } else { 1u64 << (bits - self.bits) };
        (0..count).map(move |n| Range { base: self.base + (n * step) as u32, bits })
    }
}

/// The private ranges a network may use. Never a public one: its real owner would be cut off.
const PRIVATE: [Range; 3] = [Range::of(10, 0, 0, 8), Range::of(172, 16, 0, 12), Range::of(192, 168, 0, 16)];

/// The first free range of `bits`: in `within`, or in a /16 few networks use (from
/// 10.213.0.0 on, then the rest of the private ones).
pub fn free_range(within: Option<Range>, taken: &[Range], bits: u8) -> Option<Range> {
    let pools: Vec<Range> = match within {
        Some(range) => vec![range],
        None => (213..=254).chain(128..=212).map(|n| Range::of(10, n, 0, 16)).chain((16..=31).map(|n| Range::of(172, n, 0, 16))).chain([Range::of(192, 168, 0, 16)]).collect(),
    };
    pools.into_iter().flat_map(|pool| pool.parts(bits)).find(|range| !taken.iter().any(|t| t.overlaps(range)))
}

/// Where this PC's own routes lead: the home or company network and a VPN. Read once a minute;
/// a PC that doesn't answer gives none.
pub fn pc_ranges() -> Vec<Range> {
    static READ: Mutex<Option<(Instant, Vec<Range>)>> = Mutex::new(None);
    let mut read = READ.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, ranges)) = read.as_ref() {
        if at.elapsed() < Duration::from_secs(60) {
            return ranges.clone();
        }
    }
    // On a thread of its own: a listing that hangs never holds up a start.
    let (send, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(routes_text()));
    let ranges = parse_routes(&got.recv_timeout(Duration::from_secs(20)).unwrap_or_default());
    *read = Some((Instant::now(), ranges.clone()));
    ranges
}

#[cfg(windows)]
fn routes_text() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let mut command = std::process::Command::new(Path::new(&root).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe"));
    super::engine::no_window(&mut command);
    // Its own modules, not PowerShell 7's, when Ducky was started from there.
    command.args(["-NoProfile", "-NonInteractive", "-Command", "(Get-NetRoute -AddressFamily IPv4).DestinationPrefix"]).env_remove("PSModulePath").stdin(std::process::Stdio::null());
    command.output().map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default()
}

#[cfg(not(windows))]
fn routes_text() -> String {
    let program = if cfg!(target_os = "macos") { ("netstat", vec!["-rn", "-f", "inet"]) } else { ("ip", vec!["-4", "route"]) };
    std::process::Command::new(program.0).args(program.1).stdin(std::process::Stdio::null()).output().map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default()
}

/// The private ranges in a route listing (its first column). Default routes and a VPN's two
/// halves of the whole internet name no range of their own. macOS leaves out the zeros at the end
/// (`10.89/16`), and the size too where it is the address class's own: `10` is 10.0.0.0/8 and
/// `192.168.1` is 192.168.1.0/24.
fn parse_routes(text: &str) -> Vec<Range> {
    let mut out: Vec<Range> = Vec::new();
    for word in text.lines().filter_map(|line| line.split_whitespace().next()) {
        let dots = word.split('/').next().unwrap_or_default().matches('.').count();
        if dots > 3 {
            continue;
        }
        let whole = ["8", "16", "24", "32"][dots];
        let (ip, bits) = word.split_once('/').unwrap_or((word, whole));
        let Some(range) = Range::parse(&format!("{ip}{}/{bits}", ".0".repeat(3 - dots))) else { continue };
        if range.bits >= 4 && PRIVATE.iter().any(|p| p.overlaps(&range)) && !out.contains(&range) {
            out.push(range);
        }
    }
    out
}

/// Every network of the VM, as Podman lists it (`network ls --format json`).
pub fn vm_networks<E: Commands + ?Sized>(engine: &E) -> Result<Vec<Value>, String> {
    let (_, text) = podman_out(engine, &OwnerKey::new("ducky", "networks"), &["network", "ls", "--format", "json"])?;
    serde_json::from_str(text.trim()).map_err(|e| format!("podman network ls answered something unreadable: {e}"))
}

pub fn network_named<'a>(nets: &'a [Value], name: &str) -> Option<&'a Value> {
    nets.iter().find(|n| n["name"] == name)
}

/// The IPv4 ranges of one listed network.
pub fn ranges_of(net: &Value) -> Vec<Range> {
    net["subnets"].as_array().into_iter().flatten().filter_map(|s| Range::parse(s["subnet"].as_str()?)).collect()
}

/// Which of the VM's networks use a range this PC already routes elsewhere, and what to use
/// instead. `offer` is a /16 that is free on both sides.
pub fn clashes(nets: &[Value], pc: &[Range], saved: Option<Range>) -> Value {
    let mut rows = Vec::new();
    for net in nets {
        let name = net["name"].as_str().unwrap_or_default();
        for range in ranges_of(net) {
            let with = pc.iter().find(|p| p.overlaps(&range));
            // What isn't in the chosen range moves there when it is made again.
            let old = saved.is_some_and(|s| !s.holds(&range));
            if with.is_none() && !old {
                continue;
            }
            let when = if name == "kind" {
                "A cluster keeps its range until it is made again: remove the cluster and start a new one."
            } else if name == "podman" {
                "Podman's own network keeps its range."
            } else {
                "Made again on the next start, when nothing is on it."
            };
            rows.push(json!({"network": name, "subnet": range.to_string(), "with": with.map(Range::to_string), "when": when}));
        }
    }
    let mut taken = pc.to_vec();
    taken.extend(nets.iter().flat_map(ranges_of));
    json!({"clashes": rows, "offer": free_range(None, &taken, 16).map(|r| r.to_string())})
}

// ── networks the person made ─────────────────────────────────────────────────

/// A shared network made by hand in the tab. Empty text: Ducky picks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Made {
    pub note: String,
    /// No internet: the engine's `--internal`.
    pub internal: bool,
    /// IPv6 beside IPv4; off at first.
    pub ipv6: bool,
    pub subnet: String,
    pub gateway: String,
    /// The part containers get their addresses from.
    pub ip_range: String,
    /// The chats that may join.
    pub projects: BTreeSet<String>,
}

/// The person's own choices about networks, in one file beside the ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Book {
    /// Where new networks get their range from; empty = the engine picks.
    pub range: String,
    pub made: BTreeMap<String, Made>,
}

impl Ledger {
    fn book_path(&self) -> PathBuf {
        self.path.with_file_name("networks-made.json")
    }

    /// A damaged file is an error: who may join would be unknown.
    pub fn book(&self) -> Result<Book, String> {
        match std::fs::read_to_string(self.book_path()) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("The list of your own networks (networks-made.json) can't be read: {e}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Book::default()),
            Err(error) => Err(format!("The list of your own networks can't be read: {error}")),
        }
    }

    fn change_book<T>(&self, change: impl FnOnce(&mut Book) -> Result<T, String>) -> Result<T, String> {
        let _held = LEDGER.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut book = self.book()?;
        let out = change(&mut book)?;
        let text = serde_json::to_vec_pretty(&book).map_err(|e| e.to_string())?;
        let part = self.book_path().with_extension("json.part");
        std::fs::write(&part, text).and_then(|_| std::fs::rename(&part, self.book_path())).map_err(|e| format!("Could not save the network: {e}"))?;
        Ok(out)
    }
}

/// May `chat` be on the shared network `name`? One the person made is for the projects they
/// picked. A project with a network rule may only join one without internet: an open one would
/// be a way around its gate.
fn may_join(book: &Book, chat: &str, name: &str, rules: &net_rules::Rules) -> Result<(), String> {
    let made = book.made.get(name);
    if made.is_some_and(|m| !m.projects.contains(chat)) {
        return Err(format!("{name} was made by the person for other projects. They can add this one in the Sandbox tab, Networks."));
    }
    if !rules.is_open() && !made.is_some_and(|m| m.internal) {
        return Err(format!("This project has a network rule ({}), so it can only join a shared network without internet.", rules.words()));
    }
    Ok(())
}

/// The shared networks with internet `chat` sits on: with a network rule each would be a way out.
pub fn open_shared(ledger: &Ledger, chat: &str) -> Result<Vec<String>, String> {
    let book = ledger.book()?;
    Ok(ledger.read().into_iter().filter(|(name, chats)| chats.contains_key(chat) && !book.made.get(name).is_some_and(|m| m.internal)).map(|(name, _)| name).collect())
}

/// The `podman network create` arguments: always the engine's own bridge.
fn create_args(name: &str, made: &Made) -> Vec<String> {
    let mut args: Vec<String> = ["network", "create"].map(String::from).into();
    if made.internal {
        args.push("--internal".into());
    }
    if made.ipv6 {
        args.push("--ipv6".into());
    }
    for (flag, value) in [("--subnet", &made.subnet), ("--gateway", &made.gateway), ("--ip-range", &made.ip_range)] {
        if !value.is_empty() {
            args.extend([flag.to_string(), value.clone()]);
        }
    }
    if !made.note.is_empty() {
        args.extend(["--label".to_string(), format!("ducky.note={}", made.note)]);
    }
    args.push(network_id(name));
    args
}

/// A /24 of the person's chosen range that nothing uses; None without a chosen range (the
/// engine then picks, as before).
pub fn new_subnet<E: Commands + ?Sized>(engine: &E, book: &Book) -> Result<Option<Range>, String> {
    let Some(range) = Range::parse(&book.range) else { return Ok(None) };
    let taken: Vec<Range> = vm_networks(engine)?.iter().flat_map(ranges_of).collect();
    free_range(Some(range), &taken, 24).map(Some).ok_or_else(|| format!("The address range {range} is full; choose a larger one in the Sandbox tab, Networks."))
}

/// [`new_subnet`] for a stack's own networks (`names`, as the engine calls them), each its own.
/// One that is there already keeps the addresses it has, or Compose would make it again under
/// its running services. Empty without a chosen range.
pub fn stack_subnets<E: Commands + ?Sized>(engine: &E, book: &Book, names: &[String]) -> Result<BTreeMap<String, String>, String> {
    let Some(range) = Range::parse(&book.range) else { return Ok(BTreeMap::new()) };
    let there = vm_networks(engine)?;
    let mut taken: Vec<Range> = there.iter().flat_map(ranges_of).collect();
    let mut out = BTreeMap::new();
    for name in names {
        let subnet = match network_named(&there, name) {
            Some(net) => match ranges_of(net).into_iter().find(|r| range.holds(r)) {
                Some(own) => own,
                None => continue, // from before the range: it stays as it is
            },
            None => free_range(Some(range), &taken, 24).ok_or_else(|| format!("The address range {range} is full; choose a larger one in the Sandbox tab, Networks."))?,
        };
        taken.push(subnet);
        out.insert(name.clone(), subnet.to_string());
    }
    Ok(out)
}

/// The network `name` there and as the person wants it. With a chosen range, an old one
/// outside it that nobody uses is made again.
fn make_network<E: Commands + ?Sized>(engine: &E, owner: &OwnerKey, book: &Book, name: &str, nobody: bool) -> Result<(), String> {
    let net = network_id(name);
    let mut made = book.made.get(name).cloned().unwrap_or_default();
    let mut there = podman(engine, owner, &["network", "exists", &net])? == 0;
    if let (true, true, true, Some(range)) = (there, nobody, made.subnet.is_empty(), Range::parse(&book.range)) {
        let old = network_named(&vm_networks(engine)?, &net).is_some_and(|n| ranges_of(n).iter().any(|r| !range.holds(r)));
        // Podman refuses while a container is on it: then it stays as it is.
        there = !(old && podman(engine, owner, &["network", "rm", &net]).is_ok());
    }
    if there {
        return Ok(());
    }
    if made.subnet.is_empty() {
        made.subnet = new_subnet(engine, book)?.map(|r| r.to_string()).unwrap_or_default();
    }
    let args = create_args(name, &made);
    podman(engine, owner, &args.iter().map(String::as_str).collect::<Vec<_>>()).map(drop)
}

/// A typed range, checked: private, on its boundary, and free on this PC and in the VM.
fn check_subnet(typed: &str, smallest: u8, taken: &[(Range, String)]) -> Result<Range, String> {
    let range = Range::parse(typed).ok_or_else(|| format!("'{typed}' is not an address range like 10.213.0.0/16."))?;
    if !PRIVATE.iter().any(|p| p.holds(&range)) {
        return Err(format!("{range} is a public range: the real addresses there could no longer be reached. Use one in 10.0.0.0/8, 172.16.0.0/12 or 192.168.0.0/16."));
    }
    if range.bits > smallest || range.bits < 9 {
        return Err(format!("{range} has the wrong size: use /9 to /{smallest}."));
    }
    match taken.iter().find(|(t, _)| t.overlaps(&range)) {
        Some((other, whose)) => Err(format!("{range} clashes with {other} ({whose}).")),
        None => Ok(range),
    }
}

/// `options` of a new network as a [`Made`]. An option not known here is refused by name, so
/// no driver and no driver option ever gets through.
fn made_from(options: &Value, taken: &[(Range, String)]) -> Result<Made, String> {
    let empty = Map::new();
    let options = options.as_object().unwrap_or(&empty);
    let text = |key: &str| options.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if options.get("driver").is_some_and(|d| d != "bridge") {
        return Err(format!("Ducky makes bridge networks only, never '{}': a container would sit directly on your home network.", text("driver")));
    }
    if let Some(other) = options.keys().find(|k| !["driver", "note", "internal", "ipv6", "subnet", "gateway", "ip_range", "projects"].contains(&k.as_str())) {
        return Err(format!("'{other}' is not an option of a shared network."));
    }
    let made = Made {
        note: text("note"),
        internal: options.get("internal") == Some(&Value::Bool(true)),
        ipv6: options.get("ipv6") == Some(&Value::Bool(true)),
        subnet: text("subnet"),
        gateway: text("gateway"),
        ip_range: text("ip_range"),
        projects: projects_in(options.get("projects")),
    };
    if made.note.chars().count() > 200 || made.note.chars().any(char::is_control) {
        return Err("The note is one line of at most 200 characters.".into());
    }
    if made.subnet.is_empty() {
        return if made.gateway.is_empty() && made.ip_range.is_empty() { Ok(made) } else { Err("A gateway or a container range needs the network's own range too.".into()) };
    }
    let subnet = check_subnet(&made.subnet, 28, taken)?;
    if !made.gateway.is_empty() {
        let gateway: Ipv4Addr = made.gateway.parse().map_err(|_| format!("'{}' is not an address.", made.gateway))?;
        // Not the range's own first address and not its last: those belong to the whole network.
        if u32::from(gateway) <= subnet.base || u32::from(gateway) >= subnet.last() {
            return Err(format!("The gateway {gateway} is not an address inside {subnet}."));
        }
    }
    if !made.ip_range.is_empty() && !Range::parse(&made.ip_range).is_some_and(|r| subnet.holds(&r) && r.bits <= 30) {
        return Err(format!("The container range {} is not a part of {subnet}.", made.ip_range));
    }
    Ok(made)
}

fn projects_in(value: Option<&Value>) -> BTreeSet<String> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).filter(|c| !c.is_empty()).map(String::from).collect()
}

// ── the tab's calls ──────────────────────────────────────────────────────────

/// The running container `name` in the rows: its chat, its project and the name others use.
fn running<'a>(rows: &'a [Row], name: &str) -> Option<(&'a str, String, Member)> {
    let row = rows.iter().find(|r| r.kind == "service" && r.name == name && r.state == "running" && !r.owner_chat.is_empty())?;
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let word = |key: &str| detail[key].as_str().filter(|s| !s.is_empty()).map(String::from);
    let service = word("service").or_else(|| word("given")).unwrap_or_else(|| row.name.clone());
    Some((row.owner_chat.as_str(), word("project").unwrap_or_default(), Member { container: row.name.clone(), service }))
}

/// Every shared network: who may join, who is on it, and the ranges that clash.
fn listing(ledger: &Ledger, nets: Option<&[Value]>, pc: &[Range]) -> Result<Value, String> {
    let (book, seats) = (ledger.book()?, ledger.read());
    let names: BTreeSet<&String> = book.made.keys().chain(seats.keys()).collect();
    let shared: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let made = book.made.get(name);
            let net = nets.and_then(|nets| network_named(nets, &network_id(name)));
            let on: Vec<Value> = seats.get(name).into_iter().flatten().map(|(chat, seat)| json!({"chat_id": chat, "title": seat.title, "containers": seat.members})).collect();
            json!({
                "name": name, "network": network_id(name), "by_hand": made.is_some(), "on": on,
                "note": made.map(|m| &m.note), "internal": made.is_some_and(|m| m.internal), "ipv6": made.is_some_and(|m| m.ipv6), "projects": made.map(|m| &m.projects),
                "subnet": net.map(|n| ranges_of(n).iter().map(Range::to_string).collect::<Vec<_>>().join(", ")),
            })
        })
        .collect();
    let mut out = clashes(nets.unwrap_or_default(), pc, Range::parse(&book.range));
    out["ok"] = true.into();
    out["networks"] = shared.into();
    out["range"] = book.range.into();
    // Asleep: the VM's networks are not known, and nothing woke it to ask.
    out["vm_asleep"] = nets.is_none().into();
    Ok(out)
}

/// `sandbox_network_edit(action, network, options)`: `list`; `create`, `projects` and `delete`
/// for a network made by hand; `connect` and `disconnect` one running container
/// (`{container}`); `range` for new networks (`{subnet}`, empty = automatic).
#[allow(clippy::too_many_arguments)] // the tab's three words and what they act on
fn edit<E: Commands + ?Sized>(engine: &E, awake: bool, ledger: &Ledger, rows: &[Row], pc: &dyn Fn() -> Vec<Range>, action: &str, network: &str, options: &Value) -> Result<Value, String> {
    let person = OwnerKey::new("ducky", "networks");
    let name = network.strip_prefix(PREFIX).unwrap_or(network);
    let taken = || -> Result<Vec<(Range, String)>, String> {
        let mut all: Vec<(Range, String)> = pc().into_iter().map(|r| (r, "your network or VPN".to_string())).collect();
        for net in vm_networks(engine)? {
            let whose = format!("the network {}", net["name"].as_str().unwrap_or_default());
            all.extend(ranges_of(&net).into_iter().map(|r| (r, whose.clone())));
        }
        Ok(all)
    };
    if action == "list" {
        let nets = if awake { Some(vm_networks(engine)?) } else { None };
        return listing(ledger, nets.as_deref(), &pc());
    }
    if action == "range" {
        let typed = options["subnet"].as_str().unwrap_or_default().trim();
        if !typed.is_empty() {
            // The VM's own networks may already be inside it: they are where they belong.
            check_subnet(typed, 22, &pc().into_iter().map(|r| (r, "your network or VPN".to_string())).collect::<Vec<_>>())?;
        }
        ledger.change_book(|book| {
            book.range = typed.into();
            Ok(())
        })?;
        return Ok(json!({"ok": true, "range": typed}));
    }
    net_name_ok(name)?;
    let net = network_id(name);
    match action {
        "create" => {
            if ledger.book()?.made.contains_key(name) || ledger.read().contains_key(name) {
                return Err(format!("There is already a shared network {name}."));
            }
            let made = made_from(options, &taken()?)?;
            if podman(engine, &person, &["network", "exists", &net])? == 0 {
                return Err(format!("There is already a network {net} in the VM."));
            }
            // Written first: nobody else can join between the network and its rule.
            ledger.change_book(|book| {
                book.made.insert(name.into(), made);
                Ok(())
            })?;
            let done = ledger.book().and_then(|book| make_network(engine, &person, &book, name, true));
            if let Err(why) = done {
                ledger.change_book(|book| {
                    book.made.remove(name);
                    Ok(())
                })?;
                return Err(why);
            }
        }
        "projects" => {
            let wanted = projects_in(options.get("projects"));
            if let Some((_, seat)) = ledger.read().get(name).into_iter().flatten().find(|(chat, _)| !wanted.contains(*chat)) {
                return Err(format!("{} is on {name} now: let it leave first.", if seat.title.is_empty() { "A project" } else { seat.title.as_str() }));
            }
            ledger.change_book(|book| match book.made.get_mut(name) {
                Some(made) => {
                    made.projects = wanted;
                    Ok(())
                }
                None => Err(format!("{name} was not made by hand.")),
            })?;
        }
        "delete" => {
            if !ledger.book()?.made.contains_key(name) {
                return Err(format!("{name} was not made by hand; it goes when the last project leaves."));
            }
            if ledger.read().get(name).is_some_and(|chats| !chats.is_empty()) {
                return Err(format!("{name} is in use: every project has to leave it first."));
            }
            if podman(engine, &person, &["network", "exists", &net])? == 0 {
                let (_, on) = podman_out(engine, &person, &["ps", "-a", "--filter", &format!("network={net}"), "--format", "{{.Names}}"])?;
                if let Some(first) = on.lines().map(str::trim).find(|n| !n.is_empty()) {
                    return Err(format!("{name} is in use: the container {first} is on it."));
                }
                podman(engine, &person, &["network", "rm", &net])?;
            }
            ledger.change_book(|book| {
                book.made.remove(name);
                Ok(())
            })?;
        }
        "connect" | "disconnect" => {
            let wanted = options["container"].as_str().unwrap_or_default();
            let (chat, project, member) = running(rows, wanted).ok_or_else(|| format!("No running container '{wanted}' of a project."))?;
            let owner = OwnerKey::new(chat, project.clone());
            if action == "disconnect" {
                if !ledger.read().get(name).and_then(|c| c.get(chat)).is_some_and(|s| s.members.iter().any(|m| m.container == wanted)) {
                    return Err(format!("{wanted} is not on {name}."));
                }
                podman(engine, &owner, &["network", "disconnect", &net, wanted])?;
            } else {
                let (book, seats) = (ledger.book()?, ledger.read());
                if !book.made.contains_key(name) && !seats.contains_key(name) {
                    return Err(format!("There is no shared network {name}."));
                }
                may_join(&book, chat, name, &net_rules::rules_for(chat)?)?;
                clash(&seats, name, chat, std::slice::from_ref(&member))?;
                make_network(engine, &person, &book, name, !seats.contains_key(name))?;
                connect(engine, &owner, &net, std::slice::from_ref(&member))?;
            }
            let on = action == "connect";
            ledger.update(|seats| {
                let chats = seats.entry(name.into()).or_default();
                let seat = chats.entry(chat.into()).or_default();
                if seat.title.is_empty() {
                    seat.title = project;
                }
                seat.members.retain(|m| m.container != member.container);
                if on {
                    seat.members.push(member);
                } else if seat.members.is_empty() {
                    chats.remove(chat);
                }
                if chats.is_empty() {
                    seats.remove(name);
                }
                Ok(())
            })?;
        }
        _ => return Err(format!("'{action}' is not list, create, projects, delete, connect, disconnect or range.")),
    }
    Ok(json!({"ok": true, "network": name}))
}

/// The tab's calls: the person's own clicks. A list never wakes the VM; a change does.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Map<String, Value>) -> Value {
    if let Some(later) = crate::sandbox::platform_notice::later_here("networks") {
        return later;
    }
    tokio::task::spawn_blocking(move || {
        let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let (action, network) = (said("action"), said("network"));
        let ledger = Ledger::new(paths::root().join(LEDGER_FILE));
        let rows: Vec<Row> = crate::sandbox::inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default();
        let options = args.get("options").unwrap_or(&Value::Null);
        // The networks sandboxes share are in the shared machine only ([`may_share`]).
        let out = match super::production() {
            Some(engine) => edit(engine.as_ref(), engine.state() == super::EngineState::Ready, &ledger, &rows, &pc_ranges, &action, &network, options),
            None => edit(&NoVm, false, &ledger, &rows, &pc_ranges, &action, &network, options),
        };
        out.unwrap_or_else(|why| refusal("conflict", if action == "list" { why } else { format!("{why} Nothing was changed.") }, None))
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::super::{JobResult, VmResult};
    use super::*;

    /// A fake VM: remembers which networks exist and records every podman job.
    #[derive(Default)]
    struct Vm {
        nets: Mutex<Vec<String>>,
        jobs: Mutex<Vec<Vec<String>>>,
        /// What `network ls` says besides.
        listed: Vec<Value>,
        /// What `ps` says: containers no ledger knows.
        on: Mutex<String>,
    }

    impl Commands for Vm {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            let a = job.args.clone();
            self.jobs.lock().unwrap().push(a.clone());
            let mut nets = self.nets.lock().unwrap();
            let mut said = String::new();
            let code = match a[1].as_str() {
                "exists" => i32::from(!nets.contains(&a[2])),
                "create" => {
                    nets.push(a[a.len() - 1].clone());
                    0
                }
                "ls" => {
                    said = Value::Array(self.listed.clone()).to_string();
                    0
                }
                "-a" => {
                    said = self.on.lock().unwrap().clone();
                    0
                }
                "rm" => {
                    nets.retain(|n| n != &a[2]);
                    0
                }
                _ => 0,
            };
            Ok(JobResult { exit_code: code, stdout: said.into_bytes(), stderr: Vec::new() })
        }
    }

    impl Vm {
        fn jobs(&self, verb: &str) -> Vec<Vec<String>> {
            self.jobs.lock().unwrap().iter().filter(|a| a[1] == verb).cloned().collect()
        }
    }

    struct Setup {
        root: PathBuf,
        dirs: Vec<PathBuf>,
        ledger: Ledger,
        owners: Vec<OwnerKey>,
    }

    fn setup() -> Setup {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("ducky-net-test-{}-{n}", std::process::id()));
        let dirs: Vec<PathBuf> = ["a", "b"].iter().map(|c| root.join(c)).collect();
        dirs.iter().for_each(|d| std::fs::create_dir_all(d).unwrap());
        let ledger = Ledger::new(root.join("networks.json"));
        Setup { root, dirs, ledger, owners: vec![OwnerKey::new("a", "box"), OwnerKey::new("b", "box")] }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Setup {
        fn chat(&self, i: usize) -> Chat<'_> {
            Chat { owner: &self.owners[i], title: ["API chat", "Web chat"][i], sandbox: &self.dirs[i] }
        }
    }

    fn m(container: &str, service: &str) -> Member {
        Member { container: container.into(), service: service.into() }
    }

    #[test]
    fn joining_creates_the_network_once_and_connects_each_service_by_name() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api"), m("a-db", "db")]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert_eq!(vm.jobs("create"), [["network", "create", "ducky-net-team-dev"]]);
        let connects = vm.jobs("connect");
        assert_eq!(connects.len(), 3);
        assert_eq!(connects[0], ["network", "connect", "--alias", "api", "ducky-net-team-dev", "a-api"]);
        assert_eq!(connects[2], ["network", "connect", "--alias", "web", "ducky-net-team-dev", "b-web"]);
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        assert_eq!(vm.jobs("connect").len(), 3, "joining again connects nothing twice");
        assert!(allow_prompt("team-dev").contains("Other sandboxes on it can reach this sandbox's services"));
    }

    #[test]
    fn a_bad_network_name_is_refused() {
        let (s, vm) = (setup(), Vm::default());
        for bad in ["", "-x", "Team", "a_b", "a b", "--rm", &"a".repeat(32)] {
            assert!(join(&vm, &s.ledger, &s.chat(0), bad, &[]).unwrap_err().starts_with("Not a network name"), "{bad}");
        }
        assert!(net_name_ok(&"a".repeat(31)).is_ok() && net_name_ok("0-x").is_ok());
        assert!(vm.jobs.lock().unwrap().is_empty());
        for n in ["n1", "n2", "n3", "n4"] {
            join(&vm, &s.ledger, &s.chat(0), n, &[]).unwrap();
        }
        assert!(join(&vm, &s.ledger, &s.chat(0), "n5", &[]).unwrap_err().contains("already on 4 networks"));
        assert!(join(&vm, &s.ledger, &s.chat(0), "n4", &[]).is_ok(), "rejoining one it is on is fine");
    }

    #[test]
    fn status_lists_networks_and_the_other_chats_on_them() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "solo", &[]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert_eq!(
            status(&s.ledger, "a"),
            json!([
                {"name": "solo", "network": "ducky-net-solo", "services": [], "other_chats": []},
                {"name": "team-dev", "network": "ducky-net-team-dev", "services": ["api"], "other_chats": ["Web chat"]},
            ])
        );
        assert_eq!(status(&s.ledger, "b")[0]["other_chats"], json!(["API chat"]));
        assert_eq!(status(&s.ledger, "nobody"), json!([]));
    }

    #[test]
    fn the_last_chat_to_leave_removes_the_network() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert_eq!(leave(&vm, &s.ledger, &s.chat(0), "team-dev").unwrap()["removed"], false);
        assert_eq!(vm.jobs("disconnect"), [["network", "disconnect", "ducky-net-team-dev", "a-api"]]);
        assert!(vm.jobs("rm").is_empty());
        assert!(remembered(s.chat(0).sandbox).is_empty());
        leave_all(&vm, &s.ledger, &s.chat(1)).unwrap();
        assert_eq!(vm.jobs("rm"), [["network", "rm", "ducky-net-team-dev"]]);
        assert!(s.ledger.read().is_empty());
        assert!(vm.nets.lock().unwrap().is_empty());
    }

    #[test]
    fn a_clear_without_a_vm_still_gives_every_seat_back() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "solo", &[m("a-api", "api")]).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-db", "db")]).unwrap();
        join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-web", "web")]).unwrap();
        assert!(on_any(&s.ledger, &s.chat(0)));
        // The last one out of `solo` can't remove it with no VM: the other seat still goes.
        assert!(leave_all(&NoVm, &s.ledger, &s.chat(0)).is_err());
        assert!(!on_any(&s.ledger, &s.chat(0)), "no seat or remembered network left");
        assert_eq!(status(&s.ledger, "a"), json!([]));
        assert_eq!(status(&s.ledger, "b")[0]["other_chats"], json!([]), "the other chat no longer lists it");
        // With a VM every leave works and the names come back.
        let (t, vm) = (setup(), Vm::default());
        join(&vm, &t.ledger, &t.chat(0), "solo", &[]).unwrap();
        assert_eq!(leave_all(&vm, &t.ledger, &t.chat(0)).unwrap(), ["solo"]);
        assert_eq!(Ledger::beside(&t.dirs[0]).path, t.ledger.path, "the ledger sits beside the sandboxes");
    }

    #[test]
    fn a_left_network_is_no_longer_remembered_for_a_later_stack() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[]).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "other", &[]).unwrap();
        leave(&vm, &s.ledger, &s.chat(0), "other").unwrap();
        assert_eq!(remembered(s.chat(0).sandbox), ["team-dev"]);
        // A later stack gets these from its model (stacks.rs `attach_networks`), not a second join.
        let stacks = include_str!("stacks.rs");
        assert!(stacks.contains("let joined = networks::verified(&networks::Ledger::beside(ctx.sandbox), &me);") && stacks.contains("attach_networks(&mut checked, &joined)"));
    }

    #[test]
    fn a_chat_with_its_own_machine_joins_no_shared_network() {
        assert_eq!(may_share(&super::super::Machine::Shared), Ok(()));
        let why = may_share(&super::super::Machine::Own("chat-a".into())).unwrap_err();
        assert!(why.contains("machine of its own") && why.contains("Nothing was joined"), "{why}");
    }

    #[test]
    fn only_a_membership_on_both_records_is_verified() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[]).unwrap();
        assert_eq!(verified(&s.ledger, &s.chat(0)), ["team-dev"]);
        assert!(verified(&s.ledger, &s.chat(1)).is_empty(), "another chat's seat is not this chat's");
        paths::record(s.chat(1).sandbox, "network", json!({"action": "join", "name": "team-dev"}));
        assert!(verified(&s.ledger, &s.chat(1)).is_empty(), "a manifest line alone is not membership");
        leave(&vm, &s.ledger, &s.chat(0), "team-dev").unwrap();
        let reloaded = Ledger::new(s.ledger.path.clone());
        assert!(verified(&reloaded, &s.chat(0)).is_empty(), "a leave survives a restart");
    }

    // ── made by hand ──

    /// The person's VPN, as this PC routes it.
    fn vpn() -> Vec<Range> {
        vec![Range::parse("10.89.0.0/16").unwrap()]
    }

    fn service(chat: &str, name: &str) -> Row {
        let detail = json!({"project": format!("ducky-1-{chat}"), "service": name}).to_string();
        Row { id: name.into(), kind: "service".into(), name: format!("{chat}-{name}"), owner_chat: chat.into(), state: "running".into(), detail }
    }

    fn ask(s: &Setup, vm: &Vm, action: &str, network: &str, options: Value) -> Result<Value, String> {
        let rows = [service("a", "api"), service("b", "web"), service("b", "api"), Row { state: "exited".into(), ..service("a", "old") }];
        edit(vm, true, &s.ledger, &rows, &vpn, action, network, &options)
    }

    #[test]
    fn a_network_in_use_is_not_deleted() {
        let (s, vm) = (setup(), Vm::default());
        ask(&s, &vm, "create", "backstage", json!({"projects": ["a", "b"], "note": "shop and blog"})).unwrap();
        assert_eq!(vm.jobs("create"), [["network", "create", "--label", "ducky.note=shop and blog", "ducky-net-backstage"]]);
        assert!(ask(&s, &vm, "create", "backstage", json!({})).unwrap_err().contains("already"));
        // Only the projects the person picked may join.
        ask(&s, &vm, "create", "solo", json!({"projects": ["b"]})).unwrap();
        assert!(join(&vm, &s.ledger, &s.chat(0), "solo", &[]).unwrap_err().contains("for other projects"));
        join(&vm, &s.ledger, &s.chat(0), "backstage", &[m("a-api", "api")]).unwrap();
        assert!(ask(&s, &vm, "delete", "backstage", json!({})).unwrap_err().contains("in use"));
        assert!(ask(&s, &vm, "projects", "backstage", json!({"projects": ["b"]})).unwrap_err().contains("let it leave first"));
        // The last one out leaves it: the person made it, the person deletes it.
        assert_eq!(leave(&vm, &s.ledger, &s.chat(0), "backstage").unwrap()["removed"], false);
        assert!(vm.jobs("rm").is_empty());
        *vm.on.lock().unwrap() = "stray\n".into();
        assert!(ask(&s, &vm, "delete", "backstage", json!({})).unwrap_err().contains("the container stray is on it"));
        vm.on.lock().unwrap().clear();
        ask(&s, &vm, "delete", "backstage", json!({})).unwrap();
        assert_eq!(vm.jobs("rm"), [["network", "rm", "ducky-net-backstage"]]);
        assert!(!s.ledger.book().unwrap().made.contains_key("backstage"));
        // One an agent's join made is not the person's to delete here.
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[]).unwrap();
        assert!(ask(&s, &vm, "delete", "team-dev", json!({})).unwrap_err().contains("not made by hand"));
    }

    #[test]
    fn a_closed_network_has_no_internet() {
        let (s, vm) = (setup(), Vm::default());
        ask(&s, &vm, "create", "backstage", json!({"internal": true, "projects": ["a"]})).unwrap();
        assert_eq!(vm.jobs("create"), [["network", "create", "--internal", "ducky-net-backstage"]]);
        // A project with a network rule may join this one, and no network with internet.
        let book = s.ledger.book().unwrap();
        let closed = net_rules::Rules { mode: net_rules::Mode::Listed, ..Default::default() };
        assert_eq!(may_join(&book, "a", "backstage", &closed), Ok(()));
        assert!(may_join(&book, "a", "team-dev", &closed).unwrap_err().contains("without internet"));
        join(&vm, &s.ledger, &s.chat(0), "backstage", &[]).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[]).unwrap();
        assert_eq!(open_shared(&s.ledger, "a").unwrap(), ["team-dev"]);
        // Made again with the same choice when the VM lost it.
        vm.nets.lock().unwrap().clear();
        join(&vm, &s.ledger, &s.chat(0), "backstage", &[]).unwrap();
        assert!(vm.jobs("create").last().unwrap().contains(&"--internal".to_string()));
    }

    #[test]
    fn another_driver_is_refused() {
        let (s, vm) = (setup(), Vm::default());
        for options in [json!({"driver": "macvlan"}), json!({"driver": "ipvlan"}), json!({"driver": 1}), json!({"opt": "parent=eth0"}), json!({"interface_name": "eth0"}), json!({"internal": true, "route": "0.0.0.0/0,10.0.0.1"})] {
            assert!(ask(&s, &vm, "create", "x", options.clone()).is_err(), "{options}");
        }
        assert!(ask(&s, &vm, "create", "Bad_Name", json!({})).unwrap_err().starts_with("Not a network name"));
        assert!(vm.jobs("create").is_empty() && s.ledger.book().unwrap().made.is_empty());
        ask(&s, &vm, "create", "x", json!({"driver": "bridge"})).unwrap();
    }

    #[test]
    fn one_running_container_is_connected_and_disconnected() {
        let (s, vm) = (setup(), Vm::default());
        ask(&s, &vm, "create", "backstage", json!({"projects": ["a", "b"]})).unwrap();
        ask(&s, &vm, "connect", "backstage", json!({"container": "b-web"})).unwrap();
        assert_eq!(vm.jobs("connect"), [["network", "connect", "--alias", "web", "ducky-net-backstage", "b-web"]]);
        ask(&s, &vm, "connect", "backstage", json!({"container": "a-api"})).unwrap();
        assert!(ask(&s, &vm, "connect", "backstage", json!({"container": "b-api"})).unwrap_err().contains("already on"), "two of one name");
        for no in ["a-old", "somebody-elses", ""] {
            assert!(ask(&s, &vm, "connect", "backstage", json!({"container": no})).unwrap_err().contains("No running container"), "{no}");
        }
        assert!(ask(&s, &vm, "connect", "nowhere", json!({"container": "b-web"})).unwrap_err().contains("no shared network"));
        // Joining one container is no membership: a later stack of b does not come along.
        assert!(verified(&s.ledger, &s.chat(1)).is_empty());
        ask(&s, &vm, "disconnect", "backstage", json!({"container": "b-web"})).unwrap();
        assert_eq!(vm.jobs("disconnect"), [["network", "disconnect", "ducky-net-backstage", "b-web"]]);
        assert!(!s.ledger.read()["backstage"].contains_key("b"));
        let out = ask(&s, &vm, "list", "", Value::Null).unwrap();
        assert_eq!((out["networks"][0]["name"].as_str(), out["networks"][0]["on"][0]["chat_id"].as_str()), (Some("backstage"), Some("a")));
    }

    // ── ranges ──

    fn net(name: &str, subnet: &str) -> Value {
        json!({"name": name, "driver": "bridge", "subnets": [{"subnet": subnet}]})
    }

    #[test]
    fn an_overlap_with_a_vpn_is_found() {
        let nets = [net("podman", "10.88.0.0/16"), net("shop_default", "10.89.3.0/24"), net("kind", "10.89.4.0/24")];
        let out = clashes(&nets, &vpn(), None);
        let rows = out["clashes"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0]["network"].as_str(), rows[0]["with"].as_str()), (Some("shop_default"), Some("10.89.0.0/16")));
        assert!(rows[0]["when"].as_str().unwrap().contains("next start") && rows[1]["when"].as_str().unwrap().contains("cluster"));
        assert_eq!(out["offer"], "10.213.0.0/16");
        // A company that routes all of 10.x: the offer is somewhere else.
        let company = [Range::parse("10.0.0.0/8").unwrap()];
        assert_eq!(clashes(&nets, &company, None)["offer"], "172.16.0.0/16");
        assert_eq!(clashes(&nets, &[], None)["clashes"], json!([]));
        // The route listings of the three systems.
        let windows = "255.255.255.255/32\r\n224.0.0.0/4\r\n0.0.0.0/0\r\n0.0.0.0/1\r\n10.89.0.0/16\r\n192.168.86.231/32\r\n127.0.0.0/8\r\n";
        assert_eq!(parse_routes(windows).iter().map(Range::to_string).collect::<Vec<_>>(), ["10.89.0.0/16", "192.168.86.231/32"]);
        assert_eq!(parse_routes("default via 192.168.1.1 dev wlan0\n10.89.0.0/16 dev tun0\n").len(), 1);
        assert_eq!(parse_routes("Destination Gateway\ndefault 192.168.1.1\n192.168.1/24 link#6\n10.89/16 utun3\n").iter().map(Range::to_string).collect::<Vec<_>>(), ["192.168.1.0/24", "10.89.0.0/16"]);
    }

    #[test]
    fn a_macs_short_routes_keep_their_whole_range() {
        let mac = "Routing tables\n\nInternet:\nDestination        Gateway            Flags               Netif Expire\ndefault            192.168.1.1        UGScg                 en0\n10                 10.8.0.1           UGSc                utun4\n127                127.0.0.1          UCS                   lo0\n169.254            link#6             UCS                   en0      !\n172.20             10.8.0.1           UGSc                utun4\n172.24/14          10.8.0.1           UGSc                utun4\n192.168.1          link#6             UCS                   en0      !\n192.168.1.1/32     link#6             UCS                   en0      !\n192.168.1.20       a4:5e:60:c1:2:3    UHLWI                 lo0\n";
        let ranges = parse_routes(mac);
        assert_eq!(
            ranges.iter().map(Range::to_string).collect::<Vec<_>>(),
            ["10.0.0.0/8", "172.20.0.0/16", "172.24.0.0/14", "192.168.1.0/24", "192.168.1.1/32", "192.168.1.20/32"]
        );
        // A VPN that routes all of 10.x: no new network lands in it.
        assert_eq!(free_range(None, &ranges, 24).unwrap().to_string(), "172.16.0.0/24");
    }

    #[test]
    fn a_public_range_is_refused() {
        let (s, vm) = (setup(), Vm::default());
        for bad in ["8.8.8.0/24", "0.0.0.0/0", "172.32.0.0/16", "100.64.0.0/16", "10.0.0.0/8", "10.213.0.1/16", "10.213.0.0", "10.213.0.0/33", "fd00::/64", "10.89.4.0/24", "10.0.0.0/9"] {
            assert!(ask(&s, &vm, "range", "", json!({"subnet": bad})).is_err(), "{bad}");
            assert!(ask(&s, &vm, "create", "x", json!({"subnet": bad})).is_err(), "{bad}");
        }
        assert!(ask(&s, &vm, "range", "", json!({"subnet": "8.8.0.0/16"})).unwrap_err().contains("public range"));
        assert!(ask(&s, &vm, "range", "", json!({"subnet": "10.89.0.0/20"})).unwrap_err().contains("your network or VPN"));
        assert_eq!(s.ledger.book().unwrap(), Book::default());
    }

    #[test]
    fn a_gateway_outside_the_subnet_is_refused() {
        let made = |options: Value| made_from(&options, &[]);
        for bad in ["10.214.0.1", "10.213.0.0", "10.213.0.255", "x"] {
            assert!(made(json!({"subnet": "10.213.0.0/24", "gateway": bad})).is_err(), "{bad}");
        }
        for bad in ["10.214.0.0/25", "10.213.0.0/16", "10.213.0.1/25", "x"] {
            assert!(made(json!({"subnet": "10.213.0.0/24", "ip_range": bad})).is_err(), "{bad}");
        }
        assert!(made(json!({"gateway": "10.213.0.1"})).is_err(), "no range of its own");
        let good = made(json!({"subnet": "10.213.0.0/24", "gateway": "10.213.0.254", "ip_range": "10.213.0.0/25"})).unwrap();
        assert_eq!(create_args("x", &good), ["network", "create", "--subnet", "10.213.0.0/24", "--gateway", "10.213.0.254", "--ip-range", "10.213.0.0/25", "ducky-net-x"]);
    }

    #[test]
    fn ipv6_is_off_at_first() {
        let (s, vm) = (setup(), Vm::default());
        ask(&s, &vm, "create", "plain", json!({})).unwrap();
        ask(&s, &vm, "create", "both", json!({"ipv6": true})).unwrap();
        assert_eq!(vm.jobs("create"), [vec!["network", "create", "ducky-net-plain"], vec!["network", "create", "--ipv6", "ducky-net-both"]]);
    }

    #[test]
    fn new_networks_use_the_chosen_range() {
        let vm = Vm { listed: vec![net("ducky-net-old", "10.90.0.0/24"), net("other", "10.213.0.0/24")], ..Vm::default() };
        let s = setup();
        ask(&s, &vm, "range", "", json!({"subnet": "10.213.0.0/16"})).unwrap();
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[]).unwrap();
        assert_eq!(vm.jobs("create"), [["network", "create", "--subnet", "10.213.1.0/24", "ducky-net-team-dev"]]);
        // An old one nobody is on is made again; one in use stays.
        vm.nets.lock().unwrap().push("ducky-net-old".into());
        join(&vm, &s.ledger, &s.chat(0), "old", &[]).unwrap();
        assert_eq!((vm.jobs("rm").len(), vm.jobs("create").len()), (1, 2));
        join(&vm, &s.ledger, &s.chat(1), "old", &[]).unwrap();
        assert_eq!((vm.jobs("rm").len(), vm.jobs("create").len()), (1, 2));
        let out = ask(&s, &vm, "list", "", Value::Null).unwrap();
        assert_eq!((out["range"].as_str(), out["clashes"][0]["network"].as_str(), out["clashes"][0]["with"].is_null()), (Some("10.213.0.0/16"), Some("ducky-net-old"), true));
        // Empty is automatic again.
        ask(&s, &vm, "range", "", json!({"subnet": ""})).unwrap();
        assert_eq!(new_subnet(&vm, &s.ledger.book().unwrap()), Ok(None));
    }

    #[test]
    fn a_stacks_own_networks_each_get_a_part_of_the_range() {
        let vm = Vm { listed: vec![net("p_back", "10.213.0.0/24"), net("p_old", "10.90.0.0/24")], ..Vm::default() };
        let names = ["p_back", "p_old", "p_default", "p_front"].map(String::from);
        let chosen = Book { range: "10.213.0.0/16".into(), ..Book::default() };
        let given = stack_subnets(&vm, &chosen, &names).unwrap();
        assert_eq!(given["p_back"], "10.213.0.0/24", "one that is there keeps its own");
        assert!(!given.contains_key("p_old"));
        assert_eq!((given["p_default"].as_str(), given["p_front"].as_str()), ("10.213.1.0/24", "10.213.2.0/24"));
        assert!(stack_subnets(&vm, &Book::default(), &names).unwrap().is_empty(), "no range: the engine picks");
    }

    #[test]
    fn a_damaged_list_lets_nobody_join() {
        let (s, vm) = (setup(), Vm::default());
        std::fs::write(s.ledger.book_path(), "{\"made\": {").unwrap();
        assert!(join(&vm, &s.ledger, &s.chat(0), "backstage", &[]).unwrap_err().contains("can't be read"));
        assert!(vm.jobs("create").is_empty());
    }

    #[test]
    fn a_name_clash_is_reported() {
        let (s, vm) = (setup(), Vm::default());
        join(&vm, &s.ledger, &s.chat(0), "team-dev", &[m("a-api", "api")]).unwrap();
        let err = join(&vm, &s.ledger, &s.chat(1), "team-dev", &[m("b-api", "api")]).unwrap_err();
        assert_eq!(err, "Service name api is already on team-dev: rename one.");
        assert_eq!(vm.jobs("connect").len(), 1, "nothing of B's was connected");
        assert!(status(&s.ledger, "b").as_array().unwrap().is_empty());
    }
}
