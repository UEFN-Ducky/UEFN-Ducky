//! Offline, a full disk, a slept PC and a changed network: found and answered.
//!
//! - **Internet**: [`cause_of`] tells five causes apart and [`missing`] says what can't come
//!   and what still runs. An image that is on this PC never asks the network (`registry`).
//! - **Disk**: a pull, build or backup runs under [`big_job`]. Below [`WAIT_AT`] a new one
//!   waits, below [`STOP_AT`] the running ones are stopped and tidy up after themselves.
//!   Nothing of the person's is ever deleted here.
//! - **Sleep and network changes**: the idle watch (`vm::idle::watch`) hands a jump of the
//!   clock to [`woke`] and a new way out to [`network_changed`]. One repair runs at a time: the
//!   VM's clock is set, names and ports are looked at, and what Ducky can't repair is named.
//!
//! Nothing here starts or wakes the VM. Everything but [`tab`] blocks: call it from a thread.
#![allow(clippy::disallowed_methods)]

use std::collections::VecDeque;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::notices::{self, Notice};
use super::panel::{refusal, unsupported};
use super::vm::engine::{self, Os, Paths};
use super::vm::{self, EngineState, Health as _};
use crate::api::Api;

type Fields = Map<String, Value>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

// ---------------------------------------------------------------- the internet

/// Why something from the internet didn't come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    NoNetwork,
    NoNames,
    ProxyAsks,
    HubLimit,
    AddressDown,
}

/// What this PC itself sees of the internet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    /// It has a way out.
    pub online: bool,
    /// It finds an address by its name.
    pub names: bool,
}

/// The cause in a failed tool's own words; None when it didn't fail on the internet.
pub fn cause_of(said: &str, pc: Seen) -> Option<Cause> {
    let text = said.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| text.contains(w));
    // An answer from the other side: the network works, whatever else is said.
    if has(&["proxy authentication required", "proxyconnect tcp: 407", "status code 407"]) {
        return Some(Cause::ProxyAsks);
    }
    if has(&["toomanyrequests", "too many requests", "pull rate limit"]) {
        return Some(Cause::HubLimit);
    }
    let unnamed = has(&["no such host", "name resolution", "name or service not known", "server misbehaving", "could not resolve"]);
    let unrouted = has(&["network is unreachable", "no route to host", "network is down"]);
    let silent = has(&["dial tcp", "connection refused", "connection reset", "i/o timeout", "tls handshake timeout", "bad gateway", "service unavailable", "gateway timeout"]);
    if !(unnamed || unrouted || silent) {
        return None;
    }
    Some(if !pc.online || unrouted {
        Cause::NoNetwork
    } else if unnamed {
        Cause::NoNames
    } else {
        Cause::AddressDown
    })
}

/// One sentence for `wanted` (`postgres:17`) from `host`, and what runs on without it.
pub fn missing(cause: Cause, wanted: &str, host: &str, running: &[String]) -> String {
    let why = match cause {
        Cause::NoNetwork => format!("No internet: {wanted} isn't on this PC yet."),
        Cause::NoNames => format!("The internet is there, but the name {host} isn't found: {wanted} isn't on this PC yet."),
        Cause::ProxyAsks => format!("Your proxy asks for a login: {wanted} can't be downloaded yet."),
        Cause::HubLimit => format!("{host} limits downloads for now: {wanted} has to wait."),
        Cause::AddressDown => format!("{host} doesn't answer, the rest of the internet does: {wanted} isn't on this PC yet."),
    };
    match running {
        [] => why,
        [one] => format!("{why} {one} still runs."),
        many => format!("{why} {} still run.", many.join(", ")),
    }
}

pub fn way_back(cause: Cause) -> &'static str {
    match cause {
        Cause::NoNetwork => "Connect this PC to the internet, then try again.",
        Cause::NoNames => "Check the DNS server in this PC's network settings, or turn the VPN off and on, then try again.",
        Cause::ProxyAsks => "Enter the proxy's user name and password in the Sandbox tab's settings, then try again.",
        Cause::HubLimit => "Try again in an hour, or connect your Docker Hub account on the Images page: it has a higher limit.",
        Cause::AddressDown => "Try again in a few minutes, or use a mirror in the Sandbox tab's settings.",
    }
}

/// The causes already told: one notice per cause, not one per call, until it works again.
#[derive(Default)]
pub struct Told(Mutex<Vec<Cause>>);

impl Told {
    pub const fn new() -> Told {
        Told(Mutex::new(Vec::new()))
    }

    /// True the first time `cause` is met since [`Told::works`].
    pub fn first(&self, cause: Cause) -> bool {
        let mut told = lock(&self.0);
        let new = !told.contains(&cause);
        if new {
            told.push(cause);
        }
        new
    }

    /// A download came through: the next trouble is news again.
    pub fn works(&self) {
        lock(&self.0).clear();
    }
}

static TOLD: Told = Told::new();

/// A download failed with `said`: its refusal, and one notice for everybody. None when the
/// internet isn't why.
pub fn download_failed(said: &str, wanted: &str, host: &str, running: &[String]) -> Option<Value> {
    let cause = cause_of(said, pc_sees())?;
    let text = missing(cause, wanted, host, running);
    if TOLD.first(cause) {
        found("offline", &text, true);
    }
    Some(refusal("offline", text, Some(way_back(cause))))
}

pub fn download_worked() {
    TOLD.works();
}

/// The address this PC goes out with; None without a way out. No packet is sent: connecting a
/// UDP socket only asks the routing table (the targets are addresses kept for examples).
pub fn way_out() -> Option<IpAddr> {
    let through = |from: &str, to: &str| -> Option<IpAddr> {
        let socket = UdpSocket::bind(from).ok()?;
        socket.connect(to).ok()?;
        socket.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
    };
    through("0.0.0.0:0", "192.0.2.1:53").or_else(|| through("[::]:0", "[2001:db8::1]:53"))
}

/// The name asked for to see whether names are found at all.
const A_NAME: &str = "registry-1.docker.io";

/// Whether this PC finds `host`'s address within `limit` (the OS's own lookup can hang longer).
fn finds(host: &'static str, limit: Duration) -> bool {
    let (tell, hear) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tell.send((host, 443u16).to_socket_addrs().is_ok_and(|mut found| found.next().is_some()));
    });
    hear.recv_timeout(limit).unwrap_or(false)
}

pub fn pc_sees() -> Seen {
    let online = way_out().is_some();
    Seen { online, names: online && finds(A_NAME, Duration::from_secs(5)) }
}

// ---------------------------------------------------------------- the disk

/// Below this a new big job waits.
pub const WAIT_AT: u64 = 2 << 30;
/// Below this the running ones are stopped.
pub const STOP_AT: u64 = 500 << 20;
/// Below this, with the jobs stopped, running databases are stopped too: in order, while they
/// can still write their last page.
pub const DATABASES_AT: u64 = 100 << 20;

/// A disk and what is free on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub name: String,
    pub free: u64,
}

/// The disks a big job fills. Reads only.
pub trait Disks {
    fn free(&self) -> Vec<Place>;
    /// What could go, biggest first: names for the person, never a list to delete.
    fn can_go(&self) -> Vec<(String, u64)>;
}

fn tightest(places: Vec<Place>) -> Option<Place> {
    places.into_iter().min_by_key(|p| p.free)
}

/// `1.8 GB`, `6 GB`, `420 MB`.
pub fn size(bytes: u64) -> String {
    let gb = bytes as f64 / (1u64 << 30) as f64;
    if gb < 1.0 {
        return format!("{} MB", bytes >> 20);
    }
    let text = format!("{gb:.1}");
    format!("{} GB", text.strip_suffix(".0").unwrap_or(&text))
}

/// `1.8 GB left on C: the build waits. Old images: 6 GB.`
fn disk_text(place: &Place, what: &str, can_go: &[(String, u64)]) -> String {
    let mut text = format!("{} left on {}: {what}.", size(place.free), place.name);
    for (name, bytes) in can_go.iter().take(3) {
        text.push_str(&format!(" {name}: {}.", size(*bytes)));
    }
    text
}

const DISK_FIX: &str = "Free some space on the Storage page: nothing is deleted without your click.";

type Stop = Box<dyn Fn(&str) + Send + Sync>;

struct BigJob {
    id: u64,
    /// `pull`, `build`, `backup`.
    kind: &'static str,
    name: String,
    stop: Stop,
    stopped: AtomicBool,
    /// How often it said something ([`Running::beat`]).
    beats: AtomicU64,
}

/// The big jobs running now.
#[derive(Default)]
pub struct Jobs {
    list: Mutex<Vec<Arc<BigJob>>>,
    next: AtomicU64,
    /// When the last one ended.
    ended: Mutex<Option<Instant>>,
}

/// A big job's place in the list, until it is dropped. A job that was stopped tidies up then.
pub struct Running {
    jobs: Arc<Jobs>,
    job: Arc<BigJob>,
    tidy: Option<Box<dyn FnOnce() + Send>>,
}

impl Running {
    /// The job said or got something.
    pub fn beat(&self) {
        self.job.beats.fetch_add(1, Ordering::SeqCst);
    }

    /// The disk watch stopped it.
    pub fn stopped(&self) -> bool {
        self.job.stopped.load(Ordering::SeqCst)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        lock(&self.jobs.list).retain(|j| j.id != self.job.id);
        *lock(&self.jobs.ended) = Some(Instant::now());
        if self.stopped() {
            if let Some(tidy) = self.tidy.take() {
                tidy();
            }
        }
    }
}

impl Jobs {
    /// Begin a job, or the refusal when a disk is nearly full. `stop` ends it (it gets the
    /// sentence to show); `tidy` removes only what this job itself left half done, and runs
    /// only after a stop.
    pub fn begin(self: &Arc<Self>, disks: &dyn Disks, kind: &'static str, name: &str, stop: Stop, tidy: Box<dyn FnOnce() + Send>) -> Result<Running, Value> {
        if let Some(place) = tightest(disks.free()).filter(|p| p.free < WAIT_AT) {
            return Err(refusal("disk_full", disk_text(&place, &format!("the {kind} waits"), &disks.can_go()), Some(DISK_FIX)));
        }
        let job = Arc::new(BigJob {
            id: self.next.fetch_add(1, Ordering::SeqCst),
            kind,
            name: name.to_string(),
            stop,
            stopped: AtomicBool::new(false),
            beats: AtomicU64::new(0),
        });
        lock(&self.list).push(Arc::clone(&job));
        Ok(Running { jobs: Arc::clone(self), job, tidy: Some(tidy) })
    }

    pub fn is_empty(&self) -> bool {
        lock(&self.list).is_empty()
    }

    /// How long no big job ran; None while one does.
    fn quiet_for(&self) -> Option<Duration> {
        self.is_empty().then(|| lock(&self.ended).map_or(Duration::MAX, |at| at.elapsed()))
    }

    /// One look: below [`STOP_AT`] every running job is asked to stop, once. The sentence, when
    /// something was stopped now.
    pub fn look(&self, disks: &dyn Disks) -> Option<String> {
        let place = tightest(disks.free()).filter(|p| p.free < STOP_AT)?;
        // Asked outside the lock: a job may end (and leave the list) while it is told.
        let jobs: Vec<Arc<BigJob>> = lock(&self.list).iter().filter(|j| !j.stopped.swap(true, Ordering::SeqCst)).cloned().collect();
        let first = jobs.first()?;
        let what = if jobs.len() == 1 { format!("the {} of {} was stopped", first.kind, first.name) } else { format!("{} jobs were stopped", jobs.len()) };
        let text = disk_text(&place, &what, &disks.can_go());
        for job in &jobs {
            (job.stop)(&text);
        }
        Some(text)
    }

    /// Each job's name and how often it was heard.
    fn beats(&self) -> Vec<(String, u64)> {
        lock(&self.list).iter().map(|j| (format!("{} {}", j.kind, j.name), j.beats.load(Ordering::SeqCst))).collect()
    }
}

static BIG: LazyLock<Arc<Jobs>> = LazyLock::new(Arc::default);
static WATCHING: AtomicBool = AtomicBool::new(false);

/// How long no build, pull or backup of ours ran ([`Duration::MAX`]: none since start); None
/// while one does.
pub fn quiet_for() -> Option<Duration> {
    BIG.quiet_for()
}

/// This PC's disk under Ducky's data, and that of every machine that runs.
#[derive(Default)]
struct RealDisks {
    vms: Mutex<Option<(Instant, Vec<Place>)>>,
}

/// How old a figure of the VM's disk may be: each read is a call into the VM.
const VM_DISK_FRESH: Duration = Duration::from_secs(10);

impl RealDisks {
    fn vms_free(&self) -> Vec<Place> {
        let mut kept = lock(&self.vms);
        if let Some((_, places)) = kept.as_ref().filter(|(at, _)| at.elapsed() < VM_DISK_FRESH) {
            return places.clone();
        }
        let free = |which: &vm::Machine| in_podman(which, &["info", "--format", "json"], Duration::from_secs(20)).and_then(|said| vm_free_from(&said));
        let named = |which: vm::Machine| free(&which).map(|free| Place { name: if which == vm::Machine::Shared { "the Linux VM's disk" } else { "the disk of a sandbox's own Linux machine" }.into(), free });
        let places: Vec<Place> = started_machines().into_iter().filter_map(named).collect();
        *kept = Some((Instant::now(), places.clone()));
        places
    }
}

/// Free bytes in a `podman info --format json` answer.
fn vm_free_from(info: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(info.trim()).ok()?;
    let store = &v["store"];
    Some(store["graphRootAllocated"].as_u64().filter(|all| *all > 0)?.saturating_sub(store["graphRootUsed"].as_u64()?))
}

/// What `podman system df --format json` says unused images and stopped containers hold.
fn can_go_from(df: &str) -> Vec<(String, u64)> {
    let rows: Vec<Value> = serde_json::from_str(df.trim()).unwrap_or_default();
    let mut out: Vec<(String, u64)> = rows
        .iter()
        .filter_map(|row| {
            let name = match row["Type"].as_str()?.to_lowercase().as_str() {
                "images" => "Old images",
                "containers" => "Stopped containers",
                // A volume is data: never named as something that can go.
                _ => return None,
            };
            Some((name.to_string(), row["RawReclaimable"].as_u64().filter(|b| *b >= 1 << 20)?))
        })
        .collect();
    out.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
    out
}

/// `C` for `C:\Users\…`, else words for the disk.
fn disk_name(path: &std::path::Path) -> String {
    let text = path.to_string_lossy();
    match text.as_bytes() {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => (*letter as char).to_ascii_uppercase().to_string(),
        _ => "this PC's disk".into(),
    }
}

/// The disk Ducky's data is on; None when its free space can't be read.
pub fn pc_place() -> Option<Place> {
    let data = crate::app_data_dir();
    // Unknown reads as `u64::MAX`: never "full".
    Some(super::image_archive::disk_free(&data)).filter(|free| *free != u64::MAX).map(|free| Place { name: disk_name(&data), free })
}

impl Disks for RealDisks {
    fn free(&self) -> Vec<Place> {
        pc_place().into_iter().chain(self.vms_free()).collect()
    }

    fn can_go(&self) -> Vec<(String, u64)> {
        let mut all: Vec<(String, u64)> = Vec::new();
        for which in started_machines() {
            let said = in_podman(&which, &["system", "df", "--format", "json"], Duration::from_secs(20)).unwrap_or_default();
            for (name, bytes) in can_go_from(&said) {
                match all.iter_mut().find(|(known, _)| *known == name) {
                    Some((_, sum)) => *sum += bytes,
                    None => all.push((name, bytes)),
                }
            }
        }
        all.sort_by_key(|(_, bytes)| std::cmp::Reverse(*bytes));
        all
    }
}

/// Run a pull, build or backup under the disk watch ([`Jobs::begin`]). Keep the answer until
/// the job has ended; call [`Running::beat`] for each line it prints.
pub fn big_job(kind: &'static str, name: &str, stop: Stop, tidy: Box<dyn FnOnce() + Send>) -> Result<Running, Value> {
    let running = BIG.begin(&RealDisks::default(), kind, name, stop, tidy)?;
    if !WATCHING.swap(true, Ordering::SeqCst) {
        let started = std::thread::Builder::new().name("sandbox-disk-watch".into()).spawn(watch_disks);
        if started.is_err() {
            WATCHING.store(false, Ordering::SeqCst);
        }
    }
    Ok(running)
}

/// Looks every two seconds while a big job runs, and ends with the last one.
fn watch_disks() {
    let disks = RealDisks::default();
    let mut databases_told = false;
    loop {
        std::thread::sleep(Duration::from_secs(2));
        if let Some(text) = BIG.look(&disks) {
            found("disk", &text, true);
        }
        if !databases_told && tightest(disks.free()).is_some_and(|p| p.free < DATABASES_AT) {
            databases_told = true;
            stop_databases();
        }
        if BIG.is_empty() {
            WATCHING.store(false, Ordering::SeqCst);
            // A job that began in between found the watch still marked as running.
            if BIG.is_empty() || WATCHING.swap(true, Ordering::SeqCst) {
                return;
            }
        }
    }
}

const DATABASES: [&str; 12] = ["postgres", "postgis", "timescale", "mysql", "mariadb", "mongo", "redis", "valkey", "clickhouse", "elasticsearch", "cassandra", "mssql"];

/// The running containers to stop so that no database is cut off, in order: what uses one
/// (the same compose project) first, the databases last. A project without one stays up.
fn stop_order(ps: &str) -> Vec<String> {
    let rows: Vec<Value> = serde_json::from_str(ps.trim()).unwrap_or_default();
    let name = |c: &Value| c["Names"][0].as_str().filter(|n| n.starts_with("ducky-")).map(String::from);
    let project = |c: &Value| c["Labels"]["com.docker.compose.project"].as_str().map(String::from);
    let database = |c: &Value| {
        let image = c["Image"].as_str().unwrap_or_default();
        let last = image.rsplit('/').next().unwrap_or_default();
        DATABASES.iter().any(|db| last.starts_with(db))
    };
    let running: Vec<&Value> = rows.iter().filter(|c| c["State"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("running"))).collect();
    let (databases, others): (Vec<&Value>, Vec<&Value>) = running.into_iter().partition(|c| database(c));
    let with_one: Vec<String> = databases.iter().filter_map(|c| project(c)).collect();
    let users = others.into_iter().filter(|c| project(c).is_some_and(|p| with_one.contains(&p)));
    users.chain(databases).filter_map(name).collect()
}

/// `podman stop` (the program's own end, 60 s for its last writes), one after the other.
fn stop_databases() {
    let mut stopped: Vec<String> = Vec::new();
    for which in started_machines() {
        let order = in_podman(&which, &["ps", "--format", "json"], Duration::from_secs(20)).map(|ps| stop_order(&ps)).unwrap_or_default();
        stopped.extend(order.into_iter().filter(|name| in_podman(&which, &["stop", "--time", "60", name], Duration::from_secs(90)).is_some()));
    }
    if !stopped.is_empty() {
        found("disk", &format!("The disk is full. Stopped in order, with their data kept: {}. Free some space, then start them again.", stopped.join(", ")), true);
    }
}

// ---------------------------------------------------------------- a download that went silent

/// A download without an answer for this long is ended.
pub const SILENT: Duration = Duration::from_secs(30);

/// Fewer bytes than this in [`SILENT`] are no download: Ducky's own looks come in over the
/// machine's network too (SSH), and at that speed no image is in within the hour a pull gets.
const TRICKLE: u64 = 64 * 1024;
/// Fewer written pages than this in [`SILENT`] are the machine's own log lines.
const UNPACKS: u64 = 256;

/// What the machine has done so far: bytes received, and pages its programs wrote and its disk
/// took. A layer that is in is unpacked without a word and without the network; on a slow disk
/// that takes minutes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Work {
    pub received: u64,
    pub written: u64,
}

impl Work {
    fn went_on(self, before: Work) -> bool {
        self.received.saturating_sub(before.received) >= TRICKLE || self.written.saturating_sub(before.written) >= UNPACKS
    }
}

/// Follows one download. Podman prints nothing while a big layer comes in or is unpacked, so
/// silence counts only when the machine did neither.
pub struct Quiet {
    since: Instant,
    words: u64,
    work: Option<Work>,
    unread: bool,
}

impl Quiet {
    pub fn new(now: Instant, work: Option<Work>) -> Quiet {
        Quiet { since: now, words: 0, work, unread: false }
    }

    /// Whether the download is over at `now`. `words`: how much it has said so far; `work`:
    /// what the VM has done so far, asked only after [`SILENT`] without a word. A counter
    /// that can't be read twice in a row is a VM that doesn't answer either.
    pub fn over(&mut self, words: u64, work: impl FnOnce() -> Option<Work>, now: Instant) -> bool {
        if words != self.words {
            (self.words, self.since, self.unread) = (words, now, false);
            return false;
        }
        if now.saturating_duration_since(self.since) < SILENT {
            return false;
        }
        let read = work();
        let over = match (read, self.work) {
            (Some(now), Some(before)) => !now.went_on(before),
            // The first figure there is: compared at the next look.
            (Some(_), None) => false,
            (None, _) => self.unread,
        };
        if !over {
            self.since = now;
            self.unread = read.is_none();
            self.work = read.or(self.work);
        }
        over
    }
}

/// How one try of a download ended badly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// No answer for [`SILENT`].
    Silent,
    /// The tool's own words, or the job's stop.
    Said(String),
}

/// Run a download; one that went silent is tried once more, any other end is the answer.
pub fn once_more<T>(what: &str, mut attempt: impl FnMut() -> Result<T, Ended>) -> Result<T, String> {
    for _ in 0..2 {
        match attempt() {
            Ok(done) => return Ok(done),
            Err(Ended::Said(why)) => return Err(why),
            Err(Ended::Silent) => {}
        }
    }
    Err(format!("{what} got no answer for {} seconds, twice. Check the internet connection, then try again.", SILENT.as_secs()))
}

/// One try of a download program: its output, ended when it goes silent, when `stop` is set
/// or past `limit`. `which` is the machine it downloads into. `input` is its stdin (a login's file,
/// on Lima). `on_words` runs whenever it said something.
pub fn run_download(which: &vm::Machine, mut cmd: Command, input: Option<Vec<u8>>, limit: Duration, stop: &AtomicBool, on_words: &dyn Fn()) -> Result<engine::Ran, Ended> {
    let stdin = if input.is_some() { Stdio::piped() } else { Stdio::null() };
    engine::no_window(&mut cmd).stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| Ended::Said(format!("the download did not start: {e}")))?;
    if let (Some(bytes), Some(mut pipe)) = (input, child.stdin.take()) {
        // Closed when written: the reader on the other side ends there.
        std::thread::spawn(move || std::io::Write::write_all(&mut pipe, &bytes));
    }
    let words = Arc::new(AtomicU64::new(0));
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let words = Arc::clone(&words);
        std::thread::spawn(move || {
            let (mut all, mut some) = (Vec::new(), [0u8; 4096]);
            if let Some(mut pipe) = pipe {
                while let Ok(n @ 1..) = pipe.read(&mut some) {
                    all.extend_from_slice(&some[..n]);
                    words.fetch_add(n as u64, Ordering::SeqCst);
                }
            }
            String::from_utf8_lossy(&all).into_owned()
        })
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let (began, mut heard) = (Instant::now(), 0);
    let work = || work_of(which);
    let mut quiet = Quiet::new(began, work());
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status.success()),
            Ok(None) => {}
            Err(e) => break Err(Ended::Said(e.to_string())),
        }
        let said = words.load(Ordering::SeqCst);
        if said != heard {
            heard = said;
            on_words();
        }
        if stop.load(Ordering::SeqCst) {
            break Err(Ended::Said("The download was stopped.".into()));
        }
        if began.elapsed() >= limit {
            break Err(Ended::Said(format!("The download took longer than {} minutes.", limit.as_secs().div_ceil(60))));
        }
        if quiet.over(said, work, Instant::now()) {
            break Err(Ended::Silent);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if ended.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    // Not joined after a kill: a child of the program can hold the pipes open for good.
    ended.map(|ok| engine::Ran { ok, stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

/// What the machine has done so far. A slow PC that unpacks answers late, not never.
fn work_of(which: &vm::Machine) -> Option<Work> {
    in_machine(which, false, "cat /proc/net/dev /proc/vmstat", Duration::from_secs(30)).and_then(|said| work_from(&said))
}

fn work_from(said: &str) -> Option<Work> {
    // Both: a page counts when a program writes it and again when it is on the disk, which on a
    // slow one goes on long after the last write.
    let written = said
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| matches!(*name, "nr_dirtied" | "nr_written"))
        .filter_map(|(_, count)| count.trim().parse::<u64>().ok())
        .sum();
    received_from(said).map(|received| Work { received, written })
}

/// Bytes received over the network, loopback left out.
fn received_from(dev: &str) -> Option<u64> {
    let counts: Vec<u64> = dev
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim() != "lo")
        .filter_map(|(_, rest)| rest.split_whitespace().next()?.parse().ok())
        .collect();
    (!counts.is_empty()).then(|| counts.iter().sum())
}

// ---------------------------------------------------------------- calls into the VM

/// The machines this run has used, the shared one first.
fn started_machines() -> Vec<vm::Machine> {
    engine::every_started().into_iter().map(|(which, _)| which).collect()
}

/// `podman <args>` in one of Ducky's machines: its stdout, None when it failed or didn't answer in
/// time. Only on an engine this run made; a stopped machine fails the call and stays stopped.
fn in_podman(which: &vm::Machine, args: &[&str], limit: Duration) -> Option<String> {
    let e = engine::started_of(which)?;
    let cmd = engine::podman(e.os(), &Paths::of(which), e.machine());
    engine::run_limited(cmd.command(args), limit).ok().filter(|ran| ran.ok).map(|ran| ran.stdout)
}

/// A shell script in Ducky's own machine, never in another distro.
fn in_machine(which: &vm::Machine, root: bool, script: &str, limit: Duration) -> Option<String> {
    let e = engine::started_of(which)?;
    let paths = Paths::of(which);
    let (cmd, args) = match e.os() {
        Os::Windows => {
            let mut cmd = engine::podman(Os::Windows, &paths, e.machine());
            // `podman machine …` takes no connection.
            cmd.env.retain(|(key, _)| key != "CONTAINER_CONNECTION");
            let mut args = vec!["machine".to_string(), "ssh".into(), e.machine().into()];
            args.extend(root.then(|| "sudo".to_string()));
            // ssh joins its arguments into one line: the script travels quoted.
            args.extend(["sh".into(), "-c".into(), super::wsl::quote(script)]);
            (cmd, args)
        }
        Os::Linux | Os::MacOs => {
            let mut args = vec!["shell".to_string(), e.machine().into()];
            args.extend(root.then(|| "sudo".to_string()));
            args.extend(["sh".into(), "-c".into(), script.into()]);
            (engine::limactl(&paths), args)
        }
    };
    engine::run_limited(cmd.command(&args), limit).ok().filter(|ran| ran.ok).map(|ran| ran.stdout)
}

// ---------------------------------------------------------------- sleep and network changes

/// A look that comes this much too late is a PC that slept.
pub const JUMP: Duration = Duration::from_secs(60);

/// Both clocks at one moment. A PC's running clock (`Instant`) goes on through sleep on
/// Windows and stands still on Linux and macOS; the wall clock moves on everywhere.
#[derive(Clone, Copy, Debug)]
pub struct Mark {
    pub running: Instant,
    pub wall: SystemTime,
}

/// A sleep between two looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub slept: Duration,
    /// How much of it the running clock counted: what the idle timer must leave out.
    pub counted: Duration,
}

impl Mark {
    pub fn now() -> Mark {
        Mark { running: Instant::now(), wall: SystemTime::now() }
    }

    /// The sleep between this mark and `later`, when only `expected` should have passed.
    pub fn gap(&self, later: Mark, expected: Duration) -> Option<Gap> {
        let counted = later.running.saturating_duration_since(self.running).saturating_sub(expected);
        let wall = later.wall.duration_since(self.wall).unwrap_or_default().saturating_sub(expected);
        let slept = counted.max(wall);
        (slept >= JUMP).then_some(Gap { slept, counted: if counted >= JUMP { counted } else { Duration::ZERO } })
    }
}

/// What a repair needs of the VM and this PC; a fake in tests.
pub trait Machine {
    /// The machine is on (it may still not answer).
    fn on(&self) -> bool;
    fn answers(&self) -> bool;
    /// The VM's clock minus this PC's, in seconds.
    fn clock_off(&self) -> Option<i64>;
    fn set_clock(&self) -> bool;
    /// Names are found inside the VM.
    fn names(&self) -> bool;
    /// Drop the VM's remembered names, right or wrong.
    fn forget_names(&self);
    /// Published ports that no longer take a connection.
    fn dead_ports(&self) -> Vec<(String, u16)>;
    fn pc(&self) -> Seen;
    /// The name of a VPN that is on.
    fn vpn(&self) -> Option<String>;
}

/// What a repair did or found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub text: String,
    /// The person's way on; empty when Ducky repaired it.
    pub fix: String,
}

fn repaired(text: String) -> Finding {
    Finding { text, fix: String::new() }
}

/// Seconds the VM's clock may be off: a read through ssh takes a few itself.
const CLOCK_SLACK: i64 = 10;

/// `7 h`, `12 min`, `40 s`.
pub fn span(seconds: u64) -> String {
    match seconds {
        3600.. => format!("{} h", (seconds + 1800) / 3600),
        60.. => format!("{} min", (seconds + 30) / 60),
        _ => format!("{seconds} s"),
    }
}

pub const NOT_RESPONDING: &str = "Ducky's Linux VM is on but is not answering right now.";
pub const STOP_AND_START: &str = "Stop and start it in the Sandbox tab: saved data stays.";
/// WSL's own setting, set by the person: every distro on the PC shares it.
pub const MIRRORED: &str = "Open the WSL Settings app, choose Networking, set the networking mode to Mirrored, then stop and start the VM. It counts for all your WSL distros, so Ducky doesn't change it.";
const VPN_LINUX: &str = "Turn the VPN off, or allow other programs' traffic in its settings, then stop and start the VM.";

/// The PC reaches the internet, the VM doesn't and a VPN is on.
pub fn vpn_finding(vpn: &str, windows: bool) -> Finding {
    Finding {
        text: format!("This PC reaches the internet, Ducky's Linux VM doesn't, and a VPN is on ({vpn})."),
        fix: if windows { MIRRORED } else { VPN_LINUX }.into(),
    }
}

/// After a sleep or a network change: set the clock, look at names and ports, repair what is
/// Ducky's and name the rest. A machine that is off is left alone.
pub fn repair(m: &dyn Machine, after: &str, windows: bool) -> Vec<Finding> {
    if !m.on() {
        return Vec::new();
    }
    if !m.answers() {
        return vec![Finding { text: NOT_RESPONDING.into(), fix: STOP_AND_START.into() }];
    }
    let mut out = Vec::new();
    // First: with a wrong clock every certificate looks invalid.
    if let Some(off) = m.clock_off().filter(|off| off.abs() > CLOCK_SLACK) {
        let was = format!("Clock was {} {} after {after}", span(off.unsigned_abs()), if off < 0 { "behind" } else { "ahead" });
        out.push(if m.set_clock() { repaired(format!("{was}: set.")) } else { Finding { text: format!("{was} and could not be set."), fix: STOP_AND_START.into() } });
    }
    let pc = m.pc();
    // Offline is no fault of the VM's: nothing to say until the PC itself is back.
    if pc.online && pc.names && !m.names() {
        m.forget_names();
        if m.names() {
            out.push(repaired(format!("The VM found no names after {after}: repaired.")));
        } else if let Some(vpn) = m.vpn() {
            out.push(vpn_finding(&vpn, windows));
        } else {
            out.push(Finding { text: format!("Ducky's Linux VM finds no names since {after}, this PC does."), fix: STOP_AND_START.into() });
        }
    }
    for (name, port) in m.dead_ports() {
        out.push(Finding { text: format!("Port {port} of {name} takes no connection since {after}."), fix: format!("Restart {name} in the Sandbox tab.") });
    }
    out
}

/// A job after a sleep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum After {
    /// It was heard again.
    RanOn,
    /// It is no longer in the list: its own answer says how it ended.
    Ended,
    /// Still listed and silent.
    Died,
}

/// Tell the jobs that ran on from those that died: `before` right after the wake-up, `later`
/// one [`SILENT`] on.
pub fn sort_jobs(before: &[(String, u64)], later: &[(String, u64)]) -> Vec<(String, After)> {
    before
        .iter()
        .map(|(name, heard)| {
            let now = later.iter().find(|(n, _)| n == name).map(|(_, heard)| *heard);
            let after = match now {
                None => After::Ended,
                Some(now) if now > *heard => After::RanOn,
                Some(_) => After::Died,
            };
            (name.clone(), after)
        })
        .collect()
}

fn jobs_text(sorted: &[(String, After)], after: &str) -> Option<String> {
    let named = |which: After| sorted.iter().filter(|(_, a)| *a == which).map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
    let (ran, died) = (named(After::RanOn), named(After::Died));
    match (ran.is_empty(), died.is_empty()) {
        (_, true) => None,
        (true, false) => Some(format!("Stopped by {after}: {died}. Start it again.")),
        (false, false) => Some(format!("Stopped by {after}: {died}. Start it again. Still going: {ran}.")),
    }
}

/// One repair at a time: a wake-up is often a sleep and a network change at once.
#[derive(Default)]
pub struct Repairs(AtomicBool);

impl Repairs {
    pub const fn new() -> Repairs {
        Repairs(AtomicBool::new(false))
    }

    /// Run `work` unless a repair is running; false when it was left out.
    pub fn run(&self, work: impl FnOnce()) -> bool {
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        if self.0.swap(true, Ordering::SeqCst) {
            return false;
        }
        let _done = Done(&self.0);
        work();
        true
    }
}

static REPAIRS: Repairs = Repairs::new();

/// The idle watch saw the PC wake up.
pub fn woke(gap: Gap) {
    tracing::info!(target: "sandbox_vm", slept_s = gap.slept.as_secs(), "the PC slept");
    repair_soon("sleep", false);
}

/// This PC's way out, watched for a change.
pub struct WayOut(Option<IpAddr>);

impl WayOut {
    pub fn now() -> WayOut {
        WayOut(way_out())
    }

    /// True when `now` is another way out than the last one. Going offline is no change to
    /// repair; coming back on another address is.
    pub fn changed(&mut self, now: Option<IpAddr>) -> bool {
        let changed = now.is_some() && now != self.0;
        if now.is_some() {
            self.0 = now;
        }
        changed
    }
}

/// The idle watch saw another way out (a VPN, another Wi-Fi). The PC has new addresses then,
/// so the VM's block of the PC's addresses is made again first.
pub fn network_changed() {
    repair_soon("the network change", true);
}

fn repair_soon(after: &'static str, block_again: bool) {
    let _ = std::thread::Builder::new().name("sandbox-repair".into()).spawn(move || {
        REPAIRS.run(|| {
            // The PC's own network needs a moment after a wake-up.
            std::thread::sleep(Duration::from_secs(5));
            let before = BIG.beats();
            if block_again {
                block_pc_again();
            }
            for which in started_machines() {
                let whose = if which == vm::Machine::Shared { "" } else { "A sandbox's own Linux machine: " };
                for f in repair(&Ours(which), after, cfg!(windows)) {
                    found("repair", format!("{whose}{} {}", f.text, f.fix).trim(), !f.fix.is_empty());
                }
            }
            if !before.is_empty() {
                std::thread::sleep(SILENT);
                if let Some(text) = jobs_text(&sort_jobs(&before, &BIG.beats()), after) {
                    found("repair", &text, true);
                }
            }
        });
    });
}

/// Block the PC's addresses, as they are now, from the shared machine when it answers. A chat's own
/// machine has it done by its idle watch (`idle::watch`).
fn block_pc_again() {
    let Some(e) = engine::started().filter(|_| Ours(vm::Machine::Shared).answers()) else { return };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    let said = match e.os() {
        Os::Windows => rt.block_on(super::vm::windows::block_host_again()),
        Os::Linux | Os::MacOs => rt.block_on(super::vm::macos::block_host(e.machine())),
    };
    super::vm::record_safety(&said);
}

/// One of Ducky's machines and this PC.
struct Ours(vm::Machine);

/// How long a VM that is on may take for the smallest question.
const ANSWER: Duration = Duration::from_secs(20);

impl Machine for Ours {
    fn on(&self) -> bool {
        let Some(e) = engine::started_of(&self.0) else { return false };
        match e.os() {
            Os::Windows => {
                let mut cmd = Command::new(super::wsl::wsl_exe());
                cmd.args(["--list", "--running", "--quiet"]).env("WSL_UTF8", "1");
                let ours = format!("podman-{}", e.machine());
                engine::run_limited(cmd, ANSWER).is_ok_and(|ran| ran.stdout.lines().any(|line| line.trim().trim_matches('\u{feff}') == ours))
            }
            Os::Linux | Os::MacOs => {
                let cmd = engine::limactl(&Paths::of(&self.0)).command(&["list", "--format", "{{.Status}}", e.machine()]);
                engine::run_limited(cmd, ANSWER).is_ok_and(|ran| ran.stdout.trim() == "Running")
            }
        }
    }

    fn answers(&self) -> bool {
        in_podman(&self.0, &["version"], ANSWER).is_some()
    }

    fn clock_off(&self) -> Option<i64> {
        in_machine(&self.0, false, "date +%s", ANSWER)?.trim().parse::<i64>().ok().map(|vm| vm - unix_now())
    }

    fn set_clock(&self) -> bool {
        in_machine(&self.0, true, &format!("date -u -s @{}", unix_now()), ANSWER).is_some() && self.clock_off().is_some_and(|off| off.abs() <= CLOCK_SLACK)
    }

    fn names(&self) -> bool {
        in_machine(&self.0, false, &format!("getent hosts {A_NAME}"), ANSWER).is_some()
    }

    fn forget_names(&self) {
        let _ = in_machine(&self.0, true, "resolvectl flush-caches 2>/dev/null; true", ANSWER);
    }

    fn dead_ports(&self) -> Vec<(String, u16)> {
        let ps = in_podman(&self.0, &["ps", "--format", "json"], ANSWER).unwrap_or_default();
        let dead = |port: u16| TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(1)).is_err();
        ports_from(&ps).into_iter().filter(|(_, port)| dead(*port)).collect()
    }

    fn pc(&self) -> Seen {
        pc_sees()
    }

    fn vpn(&self) -> Option<String> {
        vpn_on()
    }
}

/// How far the shared machine's clock is off while it runs, when it matters: seconds, below zero is
/// behind. This and the two below are for the set-up check, which is the shared machine's.
pub fn vm_clock_off() -> Option<i64> {
    Ours(vm::Machine::Shared).clock_off().filter(|off| off.abs() > CLOCK_SLACK)
}

/// Set the VM's clock to this PC's; read back.
pub fn set_vm_clock() -> bool {
    Ours(vm::Machine::Shared).set_clock()
}

/// `podman <args>` for the check's own repairs ([`super::check`]).
pub(super) fn podman(args: &[&str]) -> Option<String> {
    in_podman(&vm::Machine::Shared, args, ANSWER)
}

/// Each running container's TCP ports on this PC.
fn ports_from(ps: &str) -> Vec<(String, u16)> {
    let rows: Vec<Value> = serde_json::from_str(ps.trim()).unwrap_or_default();
    rows.iter()
        .flat_map(|c| {
            let name = c["Names"][0].as_str().unwrap_or_default().to_string();
            let ports = c["Ports"].as_array().cloned().unwrap_or_default();
            ports.into_iter().filter(|p| p["protocol"].as_str().is_none_or(|p| p == "tcp")).filter_map(move |p| Some((name.clone(), u16::try_from(p["host_port"].as_u64()?).ok().filter(|p| *p > 0)?)))
        })
        .collect()
}

/// Whether a network adapter's name or description is a VPN's.
fn is_vpn(adapter: &str) -> bool {
    let name = adapter.trim().to_lowercase();
    let says = ["vpn", "wireguard", "wintun", "tap-windows", "anyconnect", "fortinet", "pangp", "globalprotect", "zscaler", "tailscale", "nordlynx", "proton", "juniper", "check point virtual"];
    says.iter().any(|word| name.contains(word)) || ["tun", "wg", "ppp"].iter().any(|start| name.strip_prefix(start).is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit())))
}

/// The VPN that is on, by its adapter. Asked only when the VM has no way out: on Windows it
/// starts PowerShell. A Mac always has `utun` adapters, so there its own list of VPNs is asked.
// ponytail: a VPN app that doesn't register with macOS (a plain `wg-quick`) isn't in that list.
fn vpn_on() -> Option<String> {
    if cfg!(target_os = "macos") {
        let mut cmd = Command::new("/usr/sbin/scutil");
        cmd.args(["--nc", "list"]);
        return engine::run_limited(cmd, ANSWER).ok().and_then(|ran| mac_vpn(&ran.stdout));
    }
    let adapters = if cfg!(windows) {
        let system = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        let mut cmd = Command::new(system.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe"));
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", "Get-NetAdapter -IncludeHidden | Where-Object Status -eq 'Up' | ForEach-Object InterfaceDescription"]);
        // Its own modules, not PowerShell 7's, when Ducky was started from there.
        cmd.env_remove("PSModulePath");
        engine::run_limited(cmd, Duration::from_secs(30)).map(|ran| ran.stdout).unwrap_or_default()
    } else {
        let up = |dir: &std::path::Path| std::fs::read_to_string(dir.join("operstate")).is_ok_and(|s| s.trim() != "down");
        std::fs::read_dir("/sys/class/net").into_iter().flatten().flatten().filter(|e| up(&e.path())).map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n")
    };
    adapters.lines().map(str::trim).find(|name| is_vpn(name)).map(String::from)
}

/// The name of the connected one in `scutil --nc list`:
/// `* (Connected)  <id> VPN (com.wireguard.macos) "Office"  [VPN:com.wireguard.macos]`.
fn mac_vpn(listed: &str) -> Option<String> {
    let line = listed.lines().find(|line| line.contains("(Connected)"))?;
    Some(line.split('"').nth(1).map(str::trim).filter(|name| !name.is_empty()).unwrap_or("VPN").to_string())
}

// ---------------------------------------------------------------- what the tab shows

/// The last things found, newest last.
static FOUND: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());
const FOUND_KEPT: usize = 20;

fn found(kind: &'static str, text: &str, error: bool) {
    let mut kept = lock(&FOUND);
    kept.push_back(json!({"at": unix_now(), "kind": kind, "text": text, "error": error}));
    while kept.len() > FOUND_KEPT {
        kept.pop_front();
    }
    drop(kept);
    notices::tell(Notice { kind, text: text.to_string(), error, ..Notice::default() });
}

/// The VM's state word: a machine that is on and gives no answer is `not_responding`, never
/// `running`. The engine reads such a machine as asleep, so both of its words are looked at.
pub fn shown(state: &EngineState, on: impl FnOnce() -> bool, answers: impl FnOnce() -> bool) -> &'static str {
    match state {
        EngineState::Ready => {
            if answers() {
                "running"
            } else {
                "not_responding"
            }
        }
        EngineState::Sleeping if on() => {
            if answers() {
                "running"
            } else {
                "not_responding"
            }
        }
        EngineState::Sleeping => "stopped",
        EngineState::Starting => "starting",
        EngineState::Stopping => "stopping",
        EngineState::Absent => "not_set_up",
        // Its state could not be read, and was never known in this run.
        EngineState::Refused { reason, .. } if reason == engine::NOT_ANSWERING => "not_responding",
        EngineState::Stale | EngineState::Refused { .. } => "cannot",
    }
}

/// `sandbox_health`: `{internet, vm, disk, found}`. Reads only; blocks.
fn health() -> Value {
    let pc = pc_sees();
    let internet = match (pc.online, pc.names) {
        (true, true) => json!({"ok": true, "text": "This PC reaches the internet."}),
        (false, _) => json!({"ok": false, "text": "No internet. What is on this PC still runs.", "fix": way_back(Cause::NoNetwork)}),
        (true, false) => json!({"ok": false, "text": "The internet is there, but names aren't found. What is on this PC still runs.", "fix": way_back(Cause::NoNames)}),
    };
    // The card is the shared machine's; an own one's state is in its sandbox's Details.
    let ours = Ours(vm::Machine::Shared);
    let word = match engine::started() {
        None => "not_started",
        // Its own stop reads as asleep: not a machine that went silent.
        Some(e) if e.stopping() => "stopping",
        Some(e) => shown(&e.state(), || ours.on(), || ours.answers()),
    };
    let mut vm = json!({"state": word});
    if word == "not_responding" {
        vm["text"] = NOT_RESPONDING.into();
        vm["fix"] = STOP_AND_START.into();
        vm["actions"] = json!(["stop", "start"]);
    }
    let disks = RealDisks::default();
    // A VM that gives no answer isn't asked for its disk.
    let places = if word == "running" { disks.free() } else { pc_place().into_iter().collect() };
    let disk = match tightest(places) {
        Some(place) if place.free < WAIT_AT => {
            let can_go = if word == "running" { disks.can_go() } else { Vec::new() };
            json!({"ok": false, "free": place.free, "text": disk_text(&place, "new pulls, builds and backups wait", &can_go), "fix": DISK_FIX,
                   "can_go": can_go.iter().map(|(name, bytes)| json!({"name": name, "bytes": bytes})).collect::<Vec<_>>()})
        }
        Some(place) => json!({"ok": true, "free": place.free, "text": format!("{} free on {}.", size(place.free), place.name)}),
        None => json!({"ok": true, "text": "The free space isn't known."}),
    };
    json!({"ok": true, "internet": internet, "vm": vm, "disk": disk, "found": lock(&FOUND).iter().collect::<Vec<_>>()})
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, _args: Fields) -> Value {
    if name != "sandbox_health" {
        return unsupported(name);
    }
    tokio::task::spawn_blocking(health).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const ON: Seen = Seen { online: true, names: true };
    const OFF: Seen = Seen { online: false, names: false };

    // ── the internet ──

    #[test]
    fn a_missing_image_says_what_still_runs() {
        assert_eq!(missing(Cause::NoNetwork, "postgres:17", "docker.io", &["shop".into()]), "No internet: postgres:17 isn't on this PC yet. shop still runs.");
        assert!(way_back(Cause::NoNetwork).contains("Connect this PC"));
    }

    #[test]
    fn five_causes_give_five_sentences() {
        let cases = [
            ("dial tcp: lookup registry-1.docker.io: no such host", OFF, Cause::NoNetwork),
            ("dial tcp: lookup registry-1.docker.io: no such host", ON, Cause::NoNames),
            ("proxyconnect tcp: Proxy Authentication Required", ON, Cause::ProxyAsks),
            ("toomanyrequests: You have reached your pull rate limit", ON, Cause::HubLimit),
            ("dial tcp 1.2.3.4:443: connection refused", ON, Cause::AddressDown),
        ];
        let (mut sentences, mut fixes) = (Vec::new(), Vec::new());
        for (said, pc, want) in cases {
            assert_eq!(cause_of(said, pc), Some(want), "{said}");
            sentences.push(missing(want, "postgres:17", "docker.io", &[]));
            fixes.push(way_back(want));
        }
        for list in [&mut sentences.iter().map(String::as_str).collect::<Vec<_>>(), &mut fixes] {
            list.sort();
            list.dedup();
            assert_eq!(list.len(), 5, "{list:?}");
        }
        assert!(sentences.iter().all(|s| s.contains("postgres:17")), "each names what is missing");
        // Not the internet's fault, also when the PC is offline.
        assert_eq!(cause_of("manifest unknown", OFF), None);
        assert_eq!(cause_of("no space left on device", OFF), None);
    }

    #[test]
    fn one_notice_until_it_works_again() {
        let told = Told::new();
        assert!(told.first(Cause::NoNetwork));
        assert!(!told.first(Cause::NoNetwork), "the second call says nothing");
        assert!(told.first(Cause::HubLimit), "another cause is news");
        told.works();
        assert!(told.first(Cause::NoNetwork));
    }

    // ── the disk ──

    struct FakeDisks(AtomicU64);
    impl Disks for FakeDisks {
        fn free(&self) -> Vec<Place> {
            vec![Place { name: "the Linux VM's disk".into(), free: 900 << 30 }, Place { name: "C".into(), free: self.0.load(Ordering::SeqCst) }]
        }
        fn can_go(&self) -> Vec<(String, u64)> {
            vec![("Old images".into(), 6 << 30)]
        }
    }

    #[test]
    fn a_new_job_waits_and_names_what_can_go() {
        let disks = FakeDisks(AtomicU64::new((18 << 30) / 10));
        let jobs = Arc::new(Jobs::default());
        let refused = jobs.begin(&disks, "build", "shop", Box::new(|_| {}), Box::new(|| {})).err().unwrap();
        assert_eq!(refused["error"], "1.8 GB left on C: the build waits. Old images: 6 GB.");
        assert_eq!(refused["code"], "disk_full");
        assert!(jobs.is_empty());
    }

    #[test]
    fn a_pull_stops_and_leaves_no_half_image() {
        let store = Arc::new(Mutex::new(vec!["alpine:3".to_string()]));
        let disks = FakeDisks(AtomicU64::new(10 << 30));
        let jobs = Arc::new(Jobs::default());
        let (stop, told) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
        let (flag, count, half) = (Arc::clone(&stop), Arc::clone(&told), Arc::clone(&store));
        let running = jobs
            .begin(
                &disks,
                "pull",
                "postgres:17",
                Box::new(move |_| {
                    flag.store(true, Ordering::SeqCst);
                    count.fetch_add(1, Ordering::SeqCst);
                }),
                Box::new(move || lock(&half).retain(|i| i != "postgres:17 (half)")),
            )
            .ok()
            .unwrap();
        lock(&store).push("postgres:17 (half)".into());
        assert_eq!(jobs.look(&disks), None, "room enough");
        // Below 2 GB a running job goes on; below 500 MB it is stopped, once.
        disks.0.store(1 << 30, Ordering::SeqCst);
        assert_eq!(jobs.look(&disks), None);
        disks.0.store(400 << 20, Ordering::SeqCst);
        assert_eq!(jobs.look(&disks).unwrap(), "400 MB left on C: the pull of postgres:17 was stopped. Old images: 6 GB.");
        assert_eq!(jobs.look(&disks), None);
        assert!(stop.load(Ordering::SeqCst) && told.load(Ordering::SeqCst) == 1 && running.stopped());
        drop(running);
        assert_eq!(*lock(&store), ["alpine:3"], "only its own half image went");
        assert!(jobs.is_empty());
    }

    #[test]
    fn a_job_that_ended_well_keeps_what_it_made() {
        let tidied = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&tidied);
        let running = Arc::new(Jobs::default()).begin(&FakeDisks(AtomicU64::new(10 << 30)), "pull", "a", Box::new(|_| {}), Box::new(move || flag.store(true, Ordering::SeqCst))).ok().unwrap();
        drop(running);
        assert!(!tidied.load(Ordering::SeqCst));
    }

    #[test]
    fn nothing_is_deleted_by_itself() {
        // The one way to change the engine from here is a stop; no word of a removal stands in
        // a call, whatever the disk says.
        let source = include_str!("health_watch.rs");
        let code = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        for word in ["\"rm\"", "\"rmi\"", "\"prune\"", "\"reset\"", "\"-v\"", "remove_file", "remove_dir"] {
            assert!(!code.contains(word), "{word}");
        }
        // What can go is named, and a volume never is.
        let df = r#"[{"Type":"Images","RawReclaimable":6442450944},{"Type":"Containers","RawReclaimable":0},{"Type":"Local Volumes","RawReclaimable":99999999999}]"#;
        assert_eq!(can_go_from(df), [("Old images".to_string(), 6u64 << 30)]);
    }

    #[test]
    fn databases_are_stopped_after_what_uses_them() {
        let ps = r#"[
            {"Names":["ducky-shop-db"],"Image":"docker.io/library/postgres:17","State":"running","Labels":{"com.docker.compose.project":"shop"}},
            {"Names":["ducky-shop-web"],"Image":"docker.io/library/node:22","State":"running","Labels":{"com.docker.compose.project":"shop"}},
            {"Names":["ducky-blog"],"Image":"docker.io/library/nginx:1","State":"running","Labels":{"com.docker.compose.project":"blog"}},
            {"Names":["ducky-old-db"],"Image":"docker.io/library/mysql:8","State":"exited","Labels":null},
            {"Names":["theirs"],"Image":"docker.io/library/redis:7","State":"running","Labels":null}
        ]"#;
        assert_eq!(stop_order(ps), ["ducky-shop-web", "ducky-shop-db"]);
    }

    #[test]
    fn the_vms_free_space_and_sizes_read() {
        assert_eq!(vm_free_from(r#"{"store":{"graphRootAllocated":100,"graphRootUsed":30}}"#), Some(70));
        assert_eq!(vm_free_from("{}"), None);
        assert_eq!([size(6 << 30), size((18 << 30) / 10), size(420 << 20)], ["6 GB", "1.8 GB", "420 MB"]);
        assert_eq!(disk_name(std::path::Path::new(r"c:\Users\kim")), "C");
        assert_eq!(disk_name(std::path::Path::new("/home/kim")), "this PC's disk");
    }

    // ── a silent download ──

    #[test]
    fn a_silent_pull_ends_and_is_tried_once() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let work = |received, written| Some(Work { received, written });
        let mut q = Quiet::new(t0, work(100, 10));
        assert!(!q.over(0, || panic!("not asked yet"), at(29)));
        // A big layer comes in without a word: not silent.
        assert!(!q.over(0, || work(900_000, 10), at(30)));
        assert!(!q.over(0, || panic!("counted from the last sign"), at(59)));
        // It is in and is unpacked, on a slow disk for minutes: not silent either.
        assert!(!q.over(0, || work(900_000, 4000), at(60)));
        assert!(!q.over(0, || work(900_000, 8000), at(90)));
        // Ducky's own look and the machine's log lines are no sign of the download.
        assert!(q.over(0, || work(903_000, 8040), at(120)), "no word, no layer, nothing unpacked");
        let mut q = Quiet::new(t0, work(100, 10));
        assert!(!q.over(7, || None, at(40)), "it spoke");
        assert!(!q.over(7, || None, at(70)), "one failed read is no proof");
        assert!(q.over(7, || None, at(100)), "the VM doesn't answer either");

        let tries = Cell::new(0);
        let silent = |ends: Result<&'static str, Ended>| {
            tries.set(tries.get() + 1);
            if tries.get() == 1 { Err(Ended::Silent) } else { ends }
        };
        assert_eq!(once_more("postgres:17", || silent(Ok("in"))), Ok("in"));
        assert_eq!(tries.get(), 2);
        tries.set(0);
        let said = once_more("postgres:17", || silent(Err(Ended::Silent))).unwrap_err();
        assert!(said.starts_with("postgres:17 got no answer for 30 seconds, twice."), "{said}");
        assert_eq!(tries.get(), 2, "once more, never a third time");
        // A real answer is never asked for again.
        tries.set(0);
        let refused = once_more::<()>("x", || {
            tries.set(tries.get() + 1);
            Err(Ended::Said("denied".into()))
        });
        assert_eq!((refused, tries.get()), (Err("denied".into()), 1));
    }

    #[test]
    fn the_received_bytes_leave_loopback_out() {
        let dev = "Inter-|   Receive  |  Transmit\n face |bytes    packets\n    lo: 999 1 0\n  eth0: 1200 3 0\n  tap0:34 1 0\n";
        assert_eq!(received_from(dev), Some(1234));
        assert_eq!(received_from(""), None);
    }

    #[test]
    fn the_machines_work_is_what_came_in_and_what_was_written() {
        let said = "Inter-|   Receive  |  Transmit\n face |bytes    packets\n    lo: 999 1 0\n  eth0: 1200 3 0\nnr_free_pages 77\nnr_dirtied 500\nnr_written 40\nnr_dirty 9\n";
        assert_eq!(work_from(said), Some(Work { received: 1200, written: 540 }));
        // A kernel without the counters: the network alone, as before.
        assert_eq!(work_from("  eth0: 1200 3 0\n"), Some(Work { received: 1200, written: 0 }));
        assert_eq!(work_from("nr_dirtied 500\n"), None);
    }

    // ── sleep and network changes ──

    struct Fake {
        on: bool,
        answers: bool,
        off: Cell<i64>,
        names: Cell<bool>,
        flush_helps: bool,
        vpn: Option<&'static str>,
        dead: Vec<(String, u16)>,
        pc: Seen,
        did: RefCell<Vec<&'static str>>,
    }

    fn fake() -> Fake {
        Fake { on: true, answers: true, off: Cell::new(0), names: Cell::new(true), flush_helps: false, vpn: None, dead: Vec::new(), pc: ON, did: RefCell::default() }
    }

    impl Machine for Fake {
        fn on(&self) -> bool {
            self.on
        }
        fn answers(&self) -> bool {
            assert!(self.on, "a machine that is off is never asked");
            self.answers
        }
        fn clock_off(&self) -> Option<i64> {
            Some(self.off.get())
        }
        fn set_clock(&self) -> bool {
            self.did.borrow_mut().push("clock");
            self.off.set(0);
            true
        }
        fn names(&self) -> bool {
            self.names.get()
        }
        fn forget_names(&self) {
            self.did.borrow_mut().push("names");
            self.names.set(self.flush_helps);
        }
        fn dead_ports(&self) -> Vec<(String, u16)> {
            self.dead.clone()
        }
        fn pc(&self) -> Seen {
            self.pc
        }
        fn vpn(&self) -> Option<String> {
            self.vpn.map(String::from)
        }
    }

    #[test]
    fn a_clock_jump_starts_one_repair() {
        let t0 = Mark::now();
        let later = |running: u64, wall: u64| Mark { running: t0.running + Duration::from_secs(running), wall: t0.wall + Duration::from_secs(wall) };
        let look = Duration::from_secs(30);
        assert_eq!(t0.gap(later(31, 31), look), None, "a normal look");
        assert_eq!(t0.gap(later(80, 80), look), None, "a busy PC is not a slept one");
        let hours = 7 * 3600;
        let slept = Duration::from_secs(hours);
        // Windows' running clock went on through the sleep, Linux's stood still.
        assert_eq!(t0.gap(later(hours + 30, hours + 30), look), Some(Gap { slept, counted: slept }));
        assert_eq!(t0.gap(later(30, hours + 30), look), Some(Gap { slept, counted: Duration::ZERO }));

        let repairs = Repairs::new();
        let f = Fake { off: Cell::new(-(hours as i64)), ..fake() };
        let ran = repairs.run(|| {
            assert!(!repairs.run(|| panic!("a second repair at the same time")));
            assert_eq!(repair(&f, "sleep", true), [repaired("Clock was 7 h behind after sleep: set.".into())]);
        });
        assert!(ran && *f.did.borrow() == ["clock"]);
        assert!(repairs.run(|| assert_eq!(repair(&f, "sleep", true), [], "all in order: nothing to say")));
    }

    #[test]
    fn a_machine_that_is_off_is_left_alone() {
        assert_eq!(repair(&Fake { on: false, off: Cell::new(-9999), ..fake() }, "sleep", true), []);
    }

    #[test]
    fn a_vpn_without_a_way_out_is_named() {
        let f = Fake { names: Cell::new(false), vpn: Some("WireGuard Tunnel"), ..fake() };
        let said = repair(&f, "the network change", true);
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].text, "This PC reaches the internet, Ducky's Linux VM doesn't, and a VPN is on (WireGuard Tunnel).");
        assert!(said[0].fix.contains("WSL Settings") && said[0].fix.contains("Mirrored"));
        assert!(!vpn_finding("wg0", false).fix.contains("WSL"), "Linux has no WSL Settings");
        // Its own repair first; offline is not the VM's fault.
        let helped = repair(&Fake { names: Cell::new(false), flush_helps: true, vpn: Some("x"), ..fake() }, "sleep", true);
        assert_eq!(helped, [repaired("The VM found no names after sleep: repaired.".into())]);
        assert_eq!(repair(&Fake { names: Cell::new(false), pc: OFF, ..fake() }, "sleep", true), []);
        for yes in ["WireGuard Tunnel", "TAP-Windows Adapter V9", "Cisco AnyConnect Virtual Miniport", "tun0", "wg0", "tailscale0"] {
            assert!(is_vpn(yes), "{yes}");
        }
        for no in ["Intel(R) Wi-Fi 6 AX201", "Hyper-V Virtual Ethernet Adapter", "eth0", "wlan0", "tunnel-like", "lo"] {
            assert!(!is_vpn(no), "{no}");
        }
        // A Mac's own list names the connected one, never one that is only set up.
        let listed = "Available network connection services in the current set (*=enabled):\n* (Disconnected)   1A2B IPSec \"Home\" [IPSec]\n* (Connected)      3C4D VPN (com.wireguard.macos) \"Office\" [VPN:com.wireguard.macos]\n";
        assert_eq!(mac_vpn(listed).as_deref(), Some("Office"));
        assert_eq!(mac_vpn(&listed.replace("(Connected)", "(Disconnected)")), None);
        assert_eq!(mac_vpn("* (Connected) 3C4D VPN\n").as_deref(), Some("VPN"));
        // The networking that would change every distro on the PC is never switched on.
        let code = include_str!("health_watch.rs").split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(!code.contains("user-mode-networking"));
    }

    #[test]
    fn no_answer_is_not_running() {
        assert_eq!(shown(&EngineState::Ready, || panic!("known"), || false), "not_responding");
        // The engine reads a machine that is on and silent as asleep.
        assert_eq!(shown(&EngineState::Sleeping, || true, || false), "not_responding");
        assert_eq!(shown(&EngineState::Sleeping, || false, || panic!("off: not asked")), "stopped");
        assert_eq!(shown(&EngineState::Ready, || panic!("known"), || true), "running");
        assert_eq!(shown(&engine::MachineState::Unknown.engine_state(), || panic!("unread"), || panic!("unread")), "not_responding");
        assert_eq!(shown(&EngineState::Refused { reason: "no WSL".into(), fix: "f".into() }, || panic!("off"), || panic!("off")), "cannot");
        let said = repair(&Fake { answers: false, ..fake() }, "sleep", true);
        assert_eq!(said, [Finding { text: NOT_RESPONDING.into(), fix: STOP_AND_START.into() }]);
    }

    #[test]
    fn a_dead_port_names_its_container() {
        let said = repair(&Fake { dead: vec![("shop".into(), 8080)], ..fake() }, "sleep", true);
        assert_eq!(said[0].text, "Port 8080 of shop takes no connection since sleep.");
        let ps = r#"[{"Names":["shop"],"Ports":[{"host_port":8080,"protocol":"tcp"},{"host_port":53,"protocol":"udp"}]},{"Names":["x"],"Ports":null}]"#;
        assert_eq!(ports_from(ps), [("shop".to_string(), 8080u16)]);
    }

    #[test]
    fn jobs_that_ran_on_are_told_from_those_that_died() {
        let n = |name: &str, heard: u64| (name.to_string(), heard);
        let sorted = sort_jobs(&[n("pull a", 3), n("build b", 5), n("backup c", 1)], &[n("pull a", 3), n("build b", 9)]);
        assert_eq!(sorted.iter().map(|(_, a)| *a).collect::<Vec<_>>(), [After::Died, After::RanOn, After::Ended]);
        assert_eq!(jobs_text(&sorted, "sleep").unwrap(), "Stopped by sleep: pull a. Start it again. Still going: build b.");
        assert_eq!(jobs_text(&sorted[1..], "sleep"), None, "nothing died: nothing to say");
    }

    #[test]
    fn another_way_out_is_one_change() {
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        let mut out = WayOut(ip("192.168.1.5"));
        assert!(!out.changed(ip("192.168.1.5")));
        assert!(!out.changed(None), "offline: nothing to repair");
        assert!(!out.changed(ip("192.168.1.5")), "back as before");
        assert!(out.changed(ip("10.8.0.2")) && !out.changed(ip("10.8.0.2")));
    }
}
