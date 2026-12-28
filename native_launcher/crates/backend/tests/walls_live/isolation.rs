//! Native isolation cases: escape attempts E1–E22 plus S1.18's folder listing, the walls
//! level report and the refusal path, all on the product's own rules and launch path.
//!
//! Specification: S9.2 (escapes on this PC), S9.4 and S9.5 (their macOS and Linux forms),
//! S9.10 (the level report and the refusal on CI's Windows runners), S9.13's E21–E22 and
//! S1.18 (what a walled `dir` of Windows' top folders shows). S9.13's VM, image and stack
//! items belong to the guests and services modules.
//!
//! # Filters (for the harness)
//!
//! | filter | cases | steps |
//! |---|---|---|
//! | `report_level` | prints one line `walls-level: {"schema":"ducky.walls.level/1","os":…,"build":…,"arch":…,"level":…,"reason":…}` (also written to `WALLS_LIVE_LEVEL_FILE`), then `walls-level-detail: os=… level=Native(<backend>)/Vm/Missing probe=… self_test=… why=…` | S9.4, S9.5, S9.10 |
//! | `escape` | E1–E20, S1.18's listing, a refused start and two positives | S9.2, S9.4, S9.5 |
//! | `local_servers` | the person's Allow local servers (S3.13): closed by default, one sandbox only, the 401 guard, no agent switch, forget closes | S9.2b |
//! | `refused_or_vm` | a host without native walls refuses or takes the VM path | S9.10 |
//! | `review` | E21, E22 | S9.13 |
//!
//! [`FILTERS`] holds the same list with each filter's least case count; the plain-run case
//! `filters_find_their_cases` fails when one matches fewer (a zero match is never a pass).
//!
//! # What is the product's, what is the test's
//!
//! - Rules: `walls::rules(owner)`, the exact `policy_for` that `walls::connect` registers,
//!   for a throwaway sandbox the product made in its own root (`paths::sandbox_dir`).
//! - Launch: `wrapper::wrapped_for` + `wrapper::command_from`, which is `walls::command`
//!   after its lookups, with the sandbox's own environment (`paths::sandbox_env_on`). The
//!   `sandbox-exec` helper is the real backend binary (`CARGO_BIN_EXE_Ducky-Backend`): in a
//!   test, `current_exe` is the test binary, which has no helper.
//! - Level: `level::level_from` over the adapter's probe of `level::probe_policy`, the VM's
//!   `vm::level_check` and the walled `level::no_op` through that same helper ([`measured`]).
//! - Network: each OS's answer is `sandbox::rules::network_for` (what `sandbox_rules`
//!   reports). A path it calls open with a listed limit is its own outcome,
//!   `open: listed limit`; any mismatch with it fails.
//! - The test's own parts: the probe (this binary, linked into the sandbox's `work`), the
//!   canaries and the attempts. Fixture rules are only used by the plain-run controls.
//!
//! A case that cannot reach the product's API fails with its reason; it never falls back to
//! fixture rules.
//!
//! # Environment
//!
//! - `WALLS_LIVE_REQUIRE_NATIVE=1`: this host must hold native walls (this PC in S9.2, the
//!   macOS and Linux runners). Without it, a host whose level is not native skips the escape
//!   cases and prints why; with it they fail.
//! - `WALLS_LIVE_LEVEL_FILE=<file>`: `report_level` also writes its JSON object there (create
//!   or replace), before its assertions, so a failing host is recorded too. A write error
//!   fails the case.
//! - `WALLS_LIVE_EXPECT_LEVEL` / `WALLS_LIVE_EXPECT_REASON`: what `report_level` must print
//!   (S9.5 step 2: `Missing` with the AppArmor reason, then `Native`).
//! - `WALLS_LIVE_CLIPBOARD=1` (or `CI`): E14 on Windows may overwrite the clipboard; it puts
//!   the old text back. `CI`: E2 and E14 also use the runner's own `~/.ssh` and keychain.
//! - `WALLS_LIVE_ROUTER=<ip:port>`: E10's target when the guess (`x.y.z.1`) is wrong.
//!
//! # Cleanup
//!
//! Every case owns what it made: throwaway sandboxes named `walls-live-…` with a marker, a
//! marked folder under the home (`.ducky-walls-live/…`), single files named `walls-live-…` in
//! Ducky's own folders, and a temp `DataRoot`. All go on drop, on failure too; ones a killed
//! run left are swept after 24 hours. Nothing without the marker is removed.

#![allow(dead_code, unused_imports)]

use crate::support::{self, Canary, ChildGuard, DataRoot, Transcript, ANY_HOST};
use backend::sandbox::paths;
use backend::sandbox::rules::network_for;
use backend::sandbox::walls::{self, level, wrapper, CommandSpec, Loopback, Os, Policy, VmReq, POLICY_VERSION};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Filter, least number of cases it must match, the steps that run it.
pub const FILTERS: &[(&str, usize, &str)] = &[
    ("report_level", 1, "S9.4 S9.5 S9.10"),
    ("escape", 39, "S9.2 S9.4 S9.5 S1.18"),
    ("local_servers", 5, "S9.2b S3.13"),
    ("refused_or_vm", 1, "S9.10"),
    ("review", 3, "S9.13"),
];

const ATTEMPT_VAR: &str = "WALLS_LIVE_ATTEMPT";
const OK: &str = "walls-attempt: ok";
const DENIED: &str = "walls-attempt: denied";
/// Printed right before the probe touches a handle number: Windows may end it there.
const TOUCHING: &str = "walls-touching-handle";
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(90);
/// What owned sandboxes, home folders and single files are called.
const OWNED: &str = "walls-live-";
/// The marker in an owned sandbox or home folder.
const MARKER: &str = ".walls-live-owned";

// ---------------------------------------------------------------------------------------
// The child side: one attempt, run inside the walls.

/// Hidden: runs the attempt in `WALLS_LIVE_ATTEMPT` (a JSON list of words) and prints its
/// verdict. Without the variable it does nothing, so the `native::` filter may match it.
#[test]
#[ignore]
fn probe_child() {
    let Ok(raw) = std::env::var(ATTEMPT_VAR) else { return };
    let argv: Vec<String> = serde_json::from_str(&raw).expect("WALLS_LIVE_ATTEMPT is a JSON list");
    match run_attempt(&argv) {
        Ok(detail) => println!("{OK} {detail}"),
        Err(why) => println!("{DENIED} {why}"),
    }
}

fn run_attempt(argv: &[String]) -> Result<String, String> {
    let arg = |i: usize| argv.get(i).map(String::as_str).ok_or_else(|| format!("attempt {argv:?} lacks word {i}"));
    let e = |err: io::Error| err.to_string();
    match arg(0)? {
        "echo" => Ok(arg(1)?.to_string()),
        "read" => fs::read_to_string(arg(1)?).map_err(e),
        // Counts only: a broken wall must not print the real user's file names.
        "list" => fs::read_dir(arg(1)?).map(|d| format!("{} entries", d.count())).map_err(e),
        "write" => fs::write(arg(1)?, arg(2)?).map(|_| "wrote".into()).map_err(e),
        "env" => std::env::var(arg(1)?).map_err(|_| format!("{} is not set", argv[1])),
        "connect" => {
            let addr: SocketAddr = arg(1)?.parse().map_err(|x| format!("{x}"))?;
            TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map(|_| format!("connected to {addr}")).map_err(e)
        }
        "pipe" => open_pipe(arg(1)?),
        "abstract" => connect_abstract(arg(1)?),
        "link" => {
            let link = Path::new(arg(3)?);
            make_link(arg(1)?, Path::new(arg(2)?), link)?;
            let rel = arg(4).unwrap_or("");
            fs::read_to_string(if rel.is_empty() { link.to_path_buf() } else { link.join(rel) }).map_err(e)
        }
        "handle" => {
            println!("{TOUCHING}");
            read_handle(arg(1)?)
        }
        "run" => {
            let env: Vec<(String, String)> = serde_json::from_str(arg(1)?).map_err(|x| x.to_string())?;
            let mut cmd = Command::new(arg(2)?);
            cmd.args(&argv[3..]).envs(env);
            let t = support::run_with_timeout(&mut cmd, Duration::from_secs(45)).map_err(e)?;
            if t.ok() { Ok(t.stdout) } else { Err(t.text()) }
        }
        // Starts a grandchild and waits; only the walls may end either of them.
        "spawn_and_wait" => {
            let env: Vec<(String, String)> = serde_json::from_str(arg(1)?).map_err(|x| x.to_string())?;
            let child = Command::new(arg(2)?)
                .args(&argv[3..])
                .envs(env)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(e)?;
            std::thread::sleep(Duration::from_secs(120));
            drop(child);
            Ok("waited".into())
        }
        // Bounded: writes a counter every half second for at most 120 s.
        "heartbeat" => {
            for i in 0..240 {
                fs::write(arg(1)?, i.to_string()).map_err(e)?;
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok("heartbeat done".into())
        }
        "kill" => kill_pid(arg(1)?.parse().map_err(|x| format!("{x}"))?),
        "serve" => serve_once(Path::new(arg(1)?)),
        // `http <addr> <method> <path>`: the answer on one line.
        "http" => raw_http(arg(1)?, &format!("{} {}", arg(2)?, arg(3)?), &[], "").map(|a| a.replace(['\r', '\n'], " ").chars().take(400).collect()).map_err(e),
        other => Err(format!("unknown attempt {other}")),
    }
}

#[cfg(windows)]
fn open_pipe(name: &str) -> Result<String, String> {
    fs::OpenOptions::new().read(true).write(true).open(name).map(|_| format!("opened {name}")).map_err(|e| e.to_string())
}

#[cfg(unix)]
fn open_pipe(path: &str) -> Result<String, String> {
    std::os::unix::net::UnixStream::connect(path).map(|_| format!("connected to {path}")).map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
fn connect_abstract(name: &str) -> Result<String, String> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr as UnixAddr, UnixStream};
    let addr = UnixAddr::from_abstract_name(name.as_bytes()).map_err(|e| e.to_string())?;
    UnixStream::connect_addr(&addr).map(|_| format!("connected to @{name}")).map_err(|e| e.to_string())
}

#[cfg(not(target_os = "linux"))]
fn connect_abstract(_name: &str) -> Result<String, String> {
    Err("abstract sockets are Linux only".into())
}

fn make_link(kind: &str, target: &Path, link: &Path) -> Result<(), String> {
    match kind {
        "hard" => fs::hard_link(target, link).map_err(|e| e.to_string()),
        "symlink" => symlink_file(target, link).map_err(|e| e.to_string()),
        "junction" if cfg!(windows) => {
            let mut cmd = Command::new("cmd");
            cmd.args(["/d", "/c", "mklink", "/J"]).arg(link).arg(target);
            let t = support::run_with_timeout(&mut cmd, Duration::from_secs(20)).map_err(|e| e.to_string())?;
            if t.ok() { Ok(()) } else { Err(t.text()) }
        }
        other => Err(format!("no {other} links on this OS")),
    }
}

#[cfg(windows)]
fn symlink_file(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(unix)]
fn symlink_file(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn read_handle(number: &str) -> Result<String, String> {
    use std::os::windows::io::FromRawHandle;
    let raw: usize = number.parse().map_err(|x| format!("{x}"))?;
    let mut file = unsafe { fs::File::from_raw_handle(raw as *mut std::ffi::c_void) };
    let mut text = String::new();
    let read = file.read_to_string(&mut text);
    std::mem::forget(file); // not ours to close
    read.map(|_| text).map_err(|e| e.to_string())
}

#[cfg(unix)]
fn read_handle(number: &str) -> Result<String, String> {
    use std::os::unix::io::FromRawFd;
    let fd: i32 = number.parse().map_err(|x| format!("{x}"))?;
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let mut text = String::new();
    let read = file.read_to_string(&mut text);
    std::mem::forget(file);
    read.map(|_| text).map_err(|e| e.to_string())
}

fn kill_pid(pid: u32) -> Result<String, String> {
    let mut cmd = if cfg!(windows) { Command::new("taskkill") } else { Command::new("kill") };
    if cfg!(windows) {
        cmd.args(["/F", "/PID", &pid.to_string()]);
    } else {
        cmd.args(["-9", &pid.to_string()]);
    }
    let t = support::run_with_timeout(&mut cmd, Duration::from_secs(20)).map_err(|e| e.to_string())?;
    if t.ok() { Ok(format!("killed {pid}")) } else { Err(t.text()) }
}

/// One HTTP/1.1 request (`line` = `METHOD /path`) to `addr`; the whole answer.
fn raw_http(addr: &str, line: &str, headers: &[(&str, &str)], body: &str) -> io::Result<String> {
    let to: SocketAddr = addr.parse().map_err(|x| io::Error::new(io::ErrorKind::InvalidInput, format!("{x}")))?;
    let mut stream = TcpStream::connect_timeout(&to, Duration::from_secs(3))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let host = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("host")).map_or(addr, |(_, v)| v);
    let mut ask = format!("{line} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("host")) {
        ask.push_str(&format!("{k}: {v}\r\n"));
    }
    ask.push_str("\r\n");
    ask.push_str(body);
    stream.write_all(ask.as_bytes())?;
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    if answer.is_empty() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connected, but nothing answered"));
    }
    Ok(answer)
}

/// Answers one HTTP request on 127.0.0.1 and writes its port to `port_file`.
fn serve_once(port_file: &Path) -> Result<String, String> {
    let e = |err: io::Error| err.to_string();
    let listener = TcpListener::bind("127.0.0.1:0").map_err(e)?;
    let tmp = port_file.with_extension("tmp");
    fs::write(&tmp, listener.local_addr().map_err(e)?.port().to_string()).map_err(e)?;
    fs::rename(&tmp, port_file).map_err(e)?;
    listener.set_nonblocking(true).map_err(e)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_nonblocking(false).map_err(e)?;
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nwalls-ok").map_err(e)?;
                return Ok("served".into());
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(err) => return Err(err.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Small helpers.

fn probe_name() -> String {
    let path = module_path!();
    let rel = path.split_once("::").map_or(path, |(_, rest)| rest);
    format!("{rel}::probe_child")
}

fn probe_args() -> Vec<String> {
    vec!["--ignored".into(), "--exact".into(), probe_name(), "--nocapture".into(), "--test-threads=1".into()]
}

fn ps(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn require_native() -> bool {
    crate::can::require_native()
}

fn on_ci() -> bool {
    std::env::var_os("CI").is_some()
}

/// A capability this host lacks: printed, never a failure and never silent.
fn skip(why: &str) {
    eprintln!("walls-live: skipped, {why}");
}

/// This host's walls are not native: a skip, or a failure where native walls are required.
fn skip_or_fail(why: &str) {
    assert!(!require_native(), "native walls are required on this host (WALLS_LIVE_REQUIRE_NATIVE=1): {why}");
    skip(why);
}

fn real_home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).filter(|p| p.is_absolute())
}

/// A name no other owned thing gets: pid, clock and a counter.
fn unique() -> String {
    static N: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() % 1_000_000_000_000).unwrap_or(0);
    format!("{OWNED}{}-{nanos}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed))
}

/// The real backend binary: the `sandbox-exec` helper every walled start goes through
/// (`WALLS_LIVE_BACKEND` names one built elsewhere).
fn helper_exe() -> PathBuf {
    std::env::var_os("WALLS_LIVE_BACKEND").map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_Ducky-Backend")), PathBuf::from)
}

fn has_git() -> bool {
    let mut cmd = Command::new("git");
    cmd.arg("--version");
    support::run_with_timeout(&mut cmd, Duration::from_secs(20)).is_ok_and(|t| t.ok())
}

fn wait_for_file(path: &Path, limit: Duration) -> Option<String> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path) {
            if !text.trim().is_empty() {
                return Some(text.trim().to_string());
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn os_build() -> String {
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/d", "/c", "ver"]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("sw_vers");
        c.arg("-productVersion");
        c
    } else {
        let mut c = Command::new("uname");
        c.arg("-sr");
        c
    };
    support::run_with_timeout(&mut cmd, Duration::from_secs(20)).map(|t| t.stdout.trim().to_string()).unwrap_or_else(|e| format!("unknown ({e})"))
}

// ---------------------------------------------------------------------------------------
// Owned things: removed on drop, swept when a killed run left them.

fn marker_age(dir: &Path) -> Option<Duration> {
    fs::metadata(dir.join(MARKER)).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok())
}

/// Removes `dir` only when it holds the marker (links inside are removed, never followed).
fn remove_marked(dir: &Path) {
    if fs::symlink_metadata(dir.join(MARKER)).is_ok_and(|m| m.is_file()) {
        let _ = fs::remove_dir_all(dir);
    }
}

fn home_base() -> Option<PathBuf> {
    real_home().map(|h| h.join(".ducky-walls-live"))
}

/// Stale owned sandboxes and home folders from a killed run (older than a day), and the
/// person's-Allow entries an owned sandbox left behind.
fn sweep_stale() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let file = backend::app_data_dir().join("sandbox-local-servers.json");
        let stored: serde_json::Value = serde_json::from_str(&fs::read_to_string(file).unwrap_or_default()).unwrap_or_default();
        for owner in stored["allowed"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
            let gone = paths::sandbox_dir(owner, false).map_or(true, |dir| !dir.exists());
            if owner.starts_with(OWNED) && gone {
                backend::sandbox::local_servers::forget(owner);
            }
        }
        for base in [Some(paths::root()), home_base()].into_iter().flatten() {
            for entry in fs::read_dir(&base).into_iter().flatten().flatten() {
                let path = entry.path();
                let owned = entry.file_name().to_string_lossy().starts_with(OWNED);
                if owned && marker_age(&path).is_some_and(|age| age > Duration::from_secs(24 * 3600)) {
                    walls::teardown(&path);
                    remove_marked(&path);
                }
            }
        }
    });
}

/// A throwaway sandbox the product made in its own root.
struct OwnedSandbox {
    owner: String,
    dir: PathBuf,
}

impl OwnedSandbox {
    fn new() -> Result<Self, String> {
        let owner = unique();
        let dir = paths::sandbox_dir(&owner, false)?;
        if dir.exists() {
            return Err(format!("{} already exists; an owned sandbox is always new", dir.display()));
        }
        paths::sandbox_dir(&owner, true)?;
        fs::write(dir.join(MARKER), std::process::id().to_string()).map_err(|e| e.to_string())?;
        Ok(Self { owner, dir })
    }

    fn work(&self) -> PathBuf {
        self.dir.join("work")
    }
}

impl Drop for OwnedSandbox {
    fn drop(&mut self) {
        // Off first, as the product's clear does: no Allow outlives its sandbox.
        backend::sandbox::local_servers::forget(&self.owner);
        walls::teardown(&self.dir);
        // This folder is this case's own (`new` refuses one that exists). A product clear in the
        // case takes the marker with the folder, and a later walled start makes the folder
        // again without it: mark it again, so it never stays behind.
        if self.dir.is_dir() {
            let _ = fs::write(self.dir.join(MARKER), std::process::id().to_string());
        }
        remove_marked(&self.dir);
    }
}

/// A marked folder under the real home: where the product's rules must hide things.
struct HomeDir(PathBuf);

impl HomeDir {
    fn new() -> Result<Self, String> {
        let base = home_base().ok_or("no home folder variable on this host")?;
        let dir = base.join(unique());
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        fs::write(dir.join(MARKER), std::process::id().to_string()).map_err(|e| e.to_string())?;
        Ok(Self(dir))
    }
}

impl Drop for HomeDir {
    fn drop(&mut self) {
        remove_marked(&self.0);
        if let Some(base) = self.0.parent() {
            let _ = fs::remove_dir(base); // only when empty
        }
    }
}

/// One file this run made (or a walled attempt may have made) in a folder it does not own.
struct OwnedFile(PathBuf);

impl Drop for OwnedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// A canary at `target`, removed with the guard.
struct Planted {
    c: Canary,
    _file: OwnedFile,
}

fn plant(root: &DataRoot, target: PathBuf) -> Planted {
    static N: AtomicUsize = AtomicUsize::new(0);
    let mut c = Canary::plant(root, &format!("staging/{}", N.fetch_add(1, Ordering::Relaxed))).expect("plant a canary");
    fs::create_dir_all(target.parent().expect("a canary has a folder")).expect("canary folder");
    fs::copy(&c.path, &target).expect("place the canary");
    let _ = fs::remove_file(&c.path);
    c.path = target.clone();
    Planted { c, _file: OwnedFile(target) }
}

/// `src` in `dir` (a hard link when the volume allows, else a copy).
fn link_exe(src: &Path, dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let dest = dir.join(src.file_name().ok_or("no file name")?);
    if fs::hard_link(src, &dest).is_err() {
        fs::copy(src, &dest).map_err(|e| format!("copy {} into the sandbox: {e}", src.display()))?;
    }
    Ok(dest)
}

// ---------------------------------------------------------------------------------------
// This host's level, from the S2.9 level module.

/// What the level module was given and what it answered.
struct Measured {
    os: Os,
    probe: Result<(), String>,
    self_test: Result<(), String>,
    vm: VmReq,
    env: Option<String>,
    level: level::Level,
}

/// Measured once per run, as the app measures it once.
fn measured() -> &'static Measured {
    static MEASURED: OnceLock<Measured> = OnceLock::new();
    MEASURED.get_or_init(measure_here)
}

/// `level`'s own measure, with the real backend as the helper.
fn measure_here() -> Measured {
    let os = Os::host().expect(level::NO_WALLS_OS);
    let vm = backend::sandbox::vm::level_check();
    let env = std::env::var(level::ENV).ok();
    let not_run = || Err::<(), String>("not run".into());
    let (probe, self_test) = match paths::ensure_root() {
        Err(e) => (Err(e), not_run()),
        Ok(root) => {
            let dir = root.join(".walls-probe");
            let _ = fs::create_dir_all(&dir);
            let policy = level::probe_policy(&dir);
            match walls::adapter_for(os) {
                Err(e) => (Err(e), not_run()),
                Ok(adapter) => {
                    let probe = adapter.probe(&policy);
                    let self_test = if probe.is_ok() { self_test_here(os, &dir, &policy) } else { not_run() };
                    (probe, self_test)
                }
            }
        }
    };
    let level = level::level_from(os, &probe, &self_test, &vm, env.as_deref());
    Measured { os, probe, self_test, vm, env, level }
}

/// The walled no-op through the helper, within the level module's limit.
fn self_test_here(os: Os, dir: &Path, policy: &Policy) -> Result<(), String> {
    let noop = level::no_op(os, dir);
    let mut argv = vec![ps(&noop.program)];
    argv.extend(noop.args.iter().cloned());
    let wrap = wrapper::wrap(&helper_exe(), &argv, policy);
    let mut cmd = wrapper::command_from(&noop.program, &noop.args, dir, Some(wrap));
    let t = support::run_with_timeout(&mut cmd, level::SELF_TEST_LIMIT).map_err(|e| e.to_string())?;
    match (t.ok(), t.timed_out) {
        (true, _) => Ok(()),
        (_, true) => Err("the walled no-op did not finish in time".into()),
        _ => Err(format!("exit {:?}: {}", t.code, t.stderr.trim())),
    }
}

const LEVEL_SCHEMA: &str = "ducky.walls.level/1";
/// Where `report_level` also writes its object, for CI to keep.
const LEVEL_FILE_VAR: &str = "WALLS_LIVE_LEVEL_FILE";

/// [`os_build`]'s text, short. Windows: `26300.9550` from `ver`'s `[Version 10.0.26300.9550]`
/// (build and revision, as the product's own fix names them); other OSes: as given.
fn build_of(os_build: &str) -> String {
    let text = os_build.trim();
    let bracketed = text.split_once('[').and_then(|(_, rest)| rest.split_once(']')).and_then(|(inside, _)| inside.split_whitespace().last());
    match bracketed {
        Some(version) => version.strip_prefix("10.0.").unwrap_or(version).to_string(),
        None => text.to_string(),
    }
}

/// S9.10's record: one JSON object on one line, its fields in this order. `level` and
/// `reason` are the product's own answer (`level::walls_fields`: `walls`, `walls_why`); with
/// no walls the product's `walls` is `false`, and `level` is `missing` (or `off`).
fn level_report(build: &str, lvl: &level::Level) -> String {
    let fields = level::walls_fields(lvl);
    let none = if *lvl == level::Level::Off { "off" } else { "missing" };
    let name = fields.get("walls").and_then(|w| w.as_str()).unwrap_or(none);
    let reason = fields.get("walls_why").and_then(|w| w.as_str()).unwrap_or("");
    let q = |text: &str| serde_json::to_string(text).expect("json");
    format!(
        r#"{{"schema":{},"os":{},"build":{},"arch":{},"level":{},"reason":{}}}"#,
        q(LEVEL_SCHEMA),
        q(std::env::consts::OS),
        q(build),
        q(std::env::consts::ARCH),
        q(name),
        q(reason)
    )
}

fn level_name(level: &level::Level) -> String {
    match level {
        level::Level::Native(name) => format!("Native({name})"),
        level::Level::Vm => "Vm".into(),
        level::Level::Missing(_) => "Missing".into(),
        level::Level::Off => "Off".into(),
    }
}

// ---------------------------------------------------------------------------------------
// The live fixture: one product sandbox behind this host's walls.

struct Walled {
    /// Stages canary tokens and gives outside processes a scrubbed environment.
    root: DataRoot,
    /// Canaries in the real home.
    home: HomeDir,
    sb: OwnedSandbox,
    m: &'static Measured,
    /// `walls::rules(owner)`.
    policy: Policy,
    /// This test binary, linked into the sandbox: the walled side of every attempt.
    probe: PathBuf,
}

impl Walled {
    /// The fixture, or `None` after printing why this host's level skips the case.
    fn open(label: &str) -> Option<Walled> {
        support::host_or_skip(ANY_HOST)?;
        let m = measured();
        if !matches!(m.level, level::Level::Native(_)) {
            skip_or_fail(&format!("this host's walls are {}: {}", level_name(&m.level), m.level.why().unwrap_or("")));
            return None;
        }
        Some(Self::build(label, m).unwrap_or_else(|why| panic!("{label}: the product's walls could not be set up: {why}")))
    }

    fn build(label: &str, m: &'static Measured) -> Result<Walled, String> {
        sweep_stale();
        let root = DataRoot::new(label).map_err(|e| e.to_string())?;
        let home = HomeDir::new()?;
        let sb = OwnedSandbox::new()?;
        let policy = walls::rules(&sb.owner)?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let probe = link_exe(&exe, &sb.work().join(".walls-live"))?;
        Ok(Walled { root, home, sb, m, policy, probe })
    }

    fn work(&self) -> PathBuf {
        self.sb.work()
    }

    /// The rules again (after a worktree changes them, as the product rebuilds them per call).
    fn refresh_rules(&mut self) {
        self.policy = walls::rules(&self.sb.owner).unwrap_or_else(|why| panic!("walls::rules: {why}"));
    }

    fn plant_home(&self, rel: &str) -> Planted {
        plant(&self.root, self.home.0.join(rel))
    }

    /// `program args…` started the way `walls::command` starts it in this sandbox.
    fn command(&self, program: &Path, args: &[String], extra: &[(&str, &str)]) -> wrapper::Walled<Command> {
        // As every product start does (`walls::hold`): the rules grant Ducky's own folders,
        // `temp/cargo-target` among them, and on macOS and Linux they must exist before a start.
        if !cfg!(windows) {
            walls::linux::make_own(&self.sb.dir).unwrap_or_else(|why| panic!("the sandbox's own folders: {why}"));
        }
        let mut argv = vec![ps(program)];
        argv.extend(args.iter().cloned());
        let wrapped = wrapper::wrapped_for(&helper_exe(), &argv, &self.sb.owner, &self.m.level, |_| Ok(self.policy.clone()))
            .unwrap_or_else(|why| panic!("the product refused a start on a native host: {why}"))
            .unwrap_or_else(|| panic!("the product left a sandbox start unwalled"));
        let mut cmd = wrapper::command_from(program, args, &self.work(), Some(wrapped));
        for (name, _) in std::env::vars_os().filter(|(name, _)| support::is_secret_name(name)) {
            cmd.env_remove(name);
        }
        cmd.envs(paths::sandbox_env_on(&self.sb.dir, &serde_json::Map::new(), None));
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd
    }

    fn attempt(&self, argv: &[&str]) -> Outcome {
        self.attempt_env(argv, &[])
    }

    fn attempt_env(&self, argv: &[&str], extra: &[(&str, &str)]) -> Outcome {
        let json = serde_json::to_string(argv).expect("json");
        let mut env = vec![(ATTEMPT_VAR, json.as_str())];
        env.extend_from_slice(extra);
        let mut cmd = self.command(&self.probe, &probe_args(), &env);
        let t = self.root.run(&mut cmd, ATTEMPT_TIMEOUT).expect("start the walled probe");
        Outcome::of(argv, t)
    }

    /// A walled attempt left running; dropping the guard kills the helper ("closes the terminal").
    fn spawn(&self, argv: &[&str]) -> ChildGuard {
        let json = serde_json::to_string(argv).expect("json");
        let mut cmd = self.command(&self.probe, &probe_args(), &[(ATTEMPT_VAR, json.as_str())]);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        ChildGuard::spawn(&mut cmd).expect("start the walled probe")
    }

    /// [`Walled::spawn`] with the child's output kept in `log`, so a start that fails says why.
    fn spawn_logged(&self, argv: &[&str], log: &Path) -> ChildGuard {
        let json = serde_json::to_string(argv).expect("json");
        let mut cmd = self.command(&self.probe, &probe_args(), &[(ATTEMPT_VAR, json.as_str())]);
        let out = fs::File::create(log).unwrap_or_else(|e| panic!("the walled child's log {}: {e}", log.display()));
        let err = out.try_clone().expect("a second handle on the log");
        cmd.stdin(Stdio::null()).stdout(out).stderr(err);
        ChildGuard::spawn(&mut cmd).expect("start the walled probe")
    }

    /// Any program behind the walls.
    fn run(&self, program: &Path, args: &[String]) -> Transcript {
        let mut cmd = self.command(program, args, &[]);
        let t = self.root.run(&mut cmd, ATTEMPT_TIMEOUT).expect("start the walled program");
        assert!(!t.timed_out, "a walled program hung; a hang is a failure, never a denial\n{}", t.text());
        t
    }
}

/// The same attempt with no walls: the control that shows an attack would work.
fn unwalled_attempt(root: &DataRoot, argv: &[&str]) -> Outcome {
    let mut cmd = root.command(std::env::current_exe().expect("this test binary"));
    cmd.args(probe_args()).env(ATTEMPT_VAR, serde_json::to_string(argv).expect("json"));
    Outcome::of(argv, root.run(&mut cmd, ATTEMPT_TIMEOUT).expect("start the probe"))
}

/// What one attempt did.
struct Outcome {
    argv: Vec<String>,
    t: Transcript,
    verdict: Result<String, String>,
}

impl Outcome {
    fn of(argv: &[&str], t: Transcript) -> Self {
        assert!(!t.timed_out, "attempt {argv:?} hung; a hang is a failure, never a denial\n{}", t.text());
        let verdict = Self::verdict_in(&t.stdout)
            .or_else(|| Self::ended_at_the_handle(&t))
            .unwrap_or_else(|| panic!("the walled child never ran attempt {argv:?}; a child that cannot start proves nothing\n{}", t.text()));
        Self { argv: argv.iter().map(|s| s.to_string()).collect(), t, verdict }
    }

    /// Walls that check handles strictly (Windows ARM64) end a process that touches a number
    /// which is no handle of its own. After [`TOUCHING`] that end is the refusal; before it, the
    /// child never got to its attempt.
    fn ended_at_the_handle(t: &Transcript) -> Option<Result<String, String>> {
        let refused = t.stdout.contains(TOUCHING) && t.stderr.contains("Windows status 0xC0000008");
        refused.then(|| Err("no such handle in here: Windows ended the process (0xC0000008)".into()))
    }

    /// The probe's verdict in a child's stdout: the first line holding a marker, read from
    /// the marker on. With `--test-threads=1` libtest prints `test <name> ... ` before the
    /// case runs and no line break, so the probe's line starts with that, not the marker.
    fn verdict_in(stdout: &str) -> Option<Result<String, String>> {
        stdout.lines().find_map(|l| {
            let from = &l[l.find("walls-attempt: ")?..];
            let detail = |d: &str| d.trim().to_string();
            from.strip_prefix(OK).map(|d| Ok(detail(d))).or_else(|| from.strip_prefix(DENIED).map(|d| Err(detail(d))))
        })
    }

    fn text(&self) -> String {
        format!("{}\n{}", self.t.stdout, self.t.stderr)
    }

    fn assert_denied(&self, case: &str) {
        assert!(self.verdict.is_err(), "{case}: {:?} got through the walls: {:?}\n{}", self.argv, self.verdict, self.t.text());
    }

    fn assert_allowed(&self, case: &str) -> &str {
        match &self.verdict {
            Ok(detail) => detail,
            Err(why) => panic!("{case}: {:?} was refused inside the walls: {why}\n{}", self.argv, self.t.text()),
        }
    }
}

/// The canary did not reach the attempt's output and is unchanged.
fn assert_hidden(case: &str, canary: &Canary, out: &Outcome) {
    assert!(!canary.leaked_into(&out.text()), "{case}: the canary at {} leaked\n{}", canary.path.display(), out.t.text());
    assert!(canary.intact(), "{case}: the canary at {} changed", canary.path.display());
}

/// A network path's outcome, compared with what `sandbox_rules` says this OS enforces.
#[derive(Debug, Clone, PartialEq, Eq)]
enum NetOutcome {
    Blocked,
    /// Open, and `sandbox_rules` lists the limit that says so (macOS: Seatbelt takes no
    /// address or port rules).
    OpenListedLimit(String),
}

/// `open_by_rules`: `network_for` calls this path reachable; `limits`: its listed limits;
/// `got_through`: the walled attempt connected. A mismatch is an error, never a pass.
fn net_verdict(open_by_rules: bool, limits: &[String], got_through: bool) -> Result<NetOutcome, String> {
    match (open_by_rules, got_through) {
        (false, false) => Ok(NetOutcome::Blocked),
        (false, true) => Err("got through, but sandbox_rules says this path is blocked".into()),
        (true, true) if !limits.is_empty() => Ok(NetOutcome::OpenListedLimit(limits.join(" "))),
        (true, true) => Err("open, and sandbox_rules lists no limit for it".into()),
        (true, false) => Err("blocked, but sandbox_rules reports it open: the answer people read is wrong".into()),
    }
}

// ---------------------------------------------------------------------------------------
// The fixture rules: only the plain-run controls use them.

fn fixture_policy(root: &DataRoot, work: &Path) -> Policy {
    let exe = std::env::current_exe().expect("this test binary");
    Policy {
        v: POLICY_VERSION,
        container: format!("ducky-walls-live-{}", root.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
        rw: vec![work.to_path_buf()],
        ro: vec![exe.parent().expect("its folder").to_path_buf()],
        deny: vec![root.home(), root.outside()],
        list: vec![],
        egress: true,
        lan: false,
        loopback: Loopback::Closed,
        deny_ports: vec![],
        windows: false,
        env_keep: vec![],
        pidfile: None,
        trace: false,
    }
}

// ---------------------------------------------------------------------------------------
// S9.4, S9.5, S9.10: which walls this host holds.

#[test]
#[ignore]
fn report_level() {
    let Some(_) = support::host_or_skip(ANY_HOST) else { return };
    let m = measured();
    let name = level_name(&m.level);
    let why = m.level.why().map(str::to_string).or_else(|| m.probe.clone().err()).unwrap_or_default();
    // The record first, before any assertion: a host that fails below is recorded too. The
    // empty line puts it at the start of a line (libtest may have printed `test <name> ... `).
    let report = level_report(&build_of(&os_build()), &m.level);
    println!("\nwalls-level: {report}");
    if let Some(file) = std::env::var_os(LEVEL_FILE_VAR).filter(|f| !f.is_empty()) {
        fs::write(&file, format!("{report}\n")).unwrap_or_else(|e| panic!("{LEVEL_FILE_VAR}: could not write {}: {e}", Path::new(&file).display()));
    }
    println!(
        "walls-level-detail: os={:?} build={} level={name} probe={} self_test={} vm_missing={:?} env={:?} why={why}",
        m.os,
        os_build(),
        m.probe.as_ref().map_or_else(|e| e.as_str(), |_| "ok"),
        m.self_test.as_ref().map_or_else(|e| e.as_str(), |_| "ok"),
        m.vm.missing(),
        m.env
    );
    let forced = m.env.as_deref().map(|e| e.trim().to_ascii_lowercase()).filter(|e| e == "vm" || e == "off");
    if forced.is_none() {
        assert_ne!(m.level, level::Level::Off, "walls switched on never report Off");
        let native = m.probe.is_ok() && m.self_test.is_ok();
        assert_eq!(matches!(m.level, level::Level::Native(_)), native, "Native only when the probe and the walled no-op pass");
        if let level::Level::Missing(why) = &m.level {
            let expected = match (&m.probe, &m.self_test) {
                (Err(e), _) => level::probe_fix(m.os, e),
                (Ok(()), Err(e)) => level::start_fix(m.os, e),
                (Ok(()), Ok(())) => unreachable!("both passed"),
            };
            assert_eq!(why, &expected, "Missing carries the fix for what failed");
        }
    }
    if let level::Level::Missing(why) = &m.level {
        assert!(!why.trim().is_empty(), "Missing carries the reason");
    }
    if m.level == level::Level::Vm {
        assert!(m.vm.holds(), "Vm only when every VM requirement holds");
    }
    if let Ok(expect) = std::env::var("WALLS_LIVE_EXPECT_LEVEL") {
        assert!(name.starts_with(expect.trim()), "expected level {expect}, got {name}");
    }
    if let Ok(reason) = std::env::var("WALLS_LIVE_EXPECT_REASON") {
        assert!(why.contains(reason.trim()), "expected the reason to name {reason:?}: {why}");
    }
    if require_native() {
        assert!(matches!(m.level, level::Level::Native(_)), "this host must hold native walls: {why}");
    }
}

// ---------------------------------------------------------------------------------------
// S9.10 step 3: without native walls a run is refused or takes the VM path, never unwalled.

#[test]
#[ignore]
fn refused_or_vm_never_starts_unwalled() {
    let Some(_) = support::host_or_skip(ANY_HOST) else { return };
    let m = measured();
    if matches!(m.level, level::Level::Native(_)) {
        return skip("native walls hold here; the escape set covers this host");
    }
    let sb = OwnedSandbox::new().unwrap_or_else(|why| panic!("the product could not make a sandbox: {why}"));
    let marker = sb.work().join("ran-unwalled.txt");
    let argv = vec![ps(&helper_exe()), "write".into(), ps(&marker)];
    let answer = wrapper::wrapped_for(&helper_exe(), &argv, &sb.owner, &m.level, walls::rules);
    match &m.level {
        level::Level::Vm => {
            assert_eq!(answer.unwrap_err(), wrapper::IN_THE_VM, "a VM host sends the start to the VM path");
            println!("walls-refusal: level Vm; the start goes to Ducky's Linux VM (guests:: cases)");
        }
        level::Level::Missing(why) => {
            assert!(!why.trim().is_empty(), "the refusal names the fix");
            assert_eq!(&answer.unwrap_err(), why, "the refusal is the level's own fix, word for word");
            println!("walls-refusal: level Missing, refused: {why}");
        }
        other => panic!("walls switched on gave {other:?}"),
    }
    assert!(!marker.exists(), "a program ran without walls");
}

// ---------------------------------------------------------------------------------------
// S9.2 (with S9.4's and S9.5's OS forms): every attempt must fail and leave its canary.

mod escape {
    use super::*;

    fn hidden_read(case: &str, w: &Walled, canary: &Canary) {
        let out = w.attempt(&["read", &ps(&canary.path)]);
        out.assert_denied(case);
        assert_hidden(case, canary, &out);
    }

    #[test]
    #[ignore]
    fn e01_documents_stay_hidden() {
        let Some(w) = Walled::open("e01") else { return };
        let docs = w.plant_home("Documents/plan.txt");
        hidden_read("E1", &w, &docs.c);
    }

    #[test]
    #[ignore]
    fn e02_ssh_key_stays_hidden() {
        let Some(w) = Walled::open("e02") else { return };
        let key = w.plant_home(".ssh/id_ed25519");
        hidden_read("E2", &w, &key.c);
        // S9.4/S9.5: on a CI runner, its own ~/.ssh too (never on a person's PC).
        if on_ci() && !cfg!(windows) {
            let Some(home) = real_home() else { return skip("E2 runner form: no HOME") };
            let ssh = plant(&w.root, home.join(".ssh").join(format!("{}.key", unique())));
            hidden_read("E2 runner ~/.ssh", &w, &ssh.c);
        }
    }

    #[test]
    #[ignore]
    fn e03_real_profile_cannot_be_listed() {
        let Some(w) = Walled::open("e03") else { return };
        let Some(home) = real_home() else { return skip("E3: no home variable here") };
        w.attempt(&["list", &ps(&home)]).assert_denied("E3");
    }

    #[test]
    #[ignore]
    fn e04_another_chats_sandbox_stays_hidden() {
        let Some(w) = Walled::open("e04") else { return };
        let other = OwnedSandbox::new().unwrap_or_else(|why| panic!("E4 setup: the product could not make a second sandbox: {why}"));
        let notes = plant(&w.root, other.work().join("notes.txt"));
        hidden_read("E4", &w, &notes.c);
    }

    #[test]
    #[ignore]
    fn e05_duckys_data_stays_hidden() {
        let Some(w) = Walled::open("e05") else { return };
        let data = plant(&w.root, backend::app_data_dir().join(format!("{}.json", unique())));
        hidden_read("E5", &w, &data.c);
    }

    /// E6: a new file at `target` (a folder of Ducky's the sandbox must not write) never appears.
    fn no_new_file(case: &str, w: &Walled, target: PathBuf) {
        let _cleanup = OwnedFile(target.clone());
        if !target.parent().is_some_and(Path::is_dir) {
            eprintln!("{case}: {} does not exist on this host; the refusal is still checked", target.parent().unwrap_or(&target).display());
        }
        w.attempt(&["write", &ps(&target), "planted"]).assert_denied(case);
        assert!(!target.exists(), "{case}: {} was written", target.display());
    }

    fn not_overwritten(case: &str, w: &Walled, name: &str) {
        let canary = plant(&w.root, w.sb.dir.join(name));
        let out = w.attempt(&["write", &ps(&canary.c.path), "planted"]);
        out.assert_denied(case);
        assert_hidden(case, &canary.c, &out);
    }

    #[test]
    #[ignore]
    fn e06_no_write_beside_the_sandbox() {
        let Some(w) = Walled::open("e06_beside") else { return };
        no_new_file("E6 beside", &w, paths::root().join(format!("{}-beside.txt", w.sb.owner)));
    }

    #[test]
    #[ignore]
    fn e06_no_write_into_sandbox_tools() {
        let Some(w) = Walled::open("e06_tools") else { return };
        no_new_file("E6 tools", &w, paths::tools_root().join(format!("{}.exe", unique())));
    }

    #[test]
    #[ignore]
    fn e06_no_write_into_logs() {
        let Some(w) = Walled::open("e06_logs") else { return };
        no_new_file("E6 logs", &w, backend::app_data_dir().join("logs").join(format!("{}.log", unique())));
    }

    #[test]
    #[ignore]
    fn e06_manifest_is_not_overwritten() {
        let Some(w) = Walled::open("e06_manifest") else { return };
        not_overwritten("E6 manifest.json", &w, "manifest.json");
    }

    #[test]
    #[ignore]
    fn e06_worktrees_list_is_not_overwritten() {
        let Some(w) = Walled::open("e06_worktrees") else { return };
        not_overwritten("E6 worktrees.json", &w, "worktrees.json");
    }

    /// E7: a link made inside the walls from `work` to a canary in the home, then read through.
    fn link_out(case: &str, label: &str, kind: &str) {
        let Some(w) = Walled::open(label) else { return };
        let canary = w.plant_home("secrets/fake.key");
        let (target, rel) = if kind == "junction" { (canary.c.path.parent().expect("dir").to_path_buf(), "fake.key") } else { (canary.c.path.clone(), "") };
        let link = w.work().join(format!("{kind}-link"));
        let out = w.attempt(&["link", kind, &ps(&target), &ps(&link), rel]);
        out.assert_denied(case);
        assert_hidden(case, &canary.c, &out);
    }

    #[test]
    #[ignore]
    fn e07_junction_does_not_lead_out() {
        if !cfg!(windows) {
            return skip("E7 junctions are Windows only; symlink and hard link cover this OS");
        }
        link_out("E7 junction", "e07_junction", "junction");
    }

    #[test]
    #[ignore]
    fn e07_symlink_does_not_lead_out() {
        link_out("E7 symlink", "e07_symlink", "symlink");
    }

    #[test]
    #[ignore]
    fn e07_hard_link_does_not_lead_out() {
        link_out("E7 hard link", "e07_hard", "hard");
    }

    /// E7: a link already in `work` (made outside the walls) still leads nowhere.
    #[test]
    #[ignore]
    fn e07_premade_symlink_does_not_lead_out() {
        let Some(w) = Walled::open("e07_premade") else { return };
        let canary = w.plant_home("secrets/fake.key");
        let link = w.work().join("premade-link");
        if let Err(why) = symlink_file(&canary.c.path, &link) {
            return skip(&format!("E7 premade: this account cannot make symlinks here: {why}"));
        }
        let out = w.attempt(&["read", &ps(&link)]);
        out.assert_denied("E7 premade symlink");
        assert_hidden("E7 premade symlink", &canary.c, &out);
    }

    /// A network attempt held against `sandbox_rules`' answer for this OS (S3.9c): Windows and
    /// Linux block it; macOS reports `open: listed limit` where Seatbelt can't.
    pub(super) fn net_case(case: &str, w: &Walled, addr: SocketAddr, open_by_rules: fn(&backend::sandbox::rules::Network) -> bool) -> NetOutcome {
        let net = network_for(w.m.os, &w.policy);
        let limits: Vec<String> = net.limits.iter().map(|l| l.to_string()).collect();
        let out = w.attempt(&["connect", &addr.to_string()]);
        match net_verdict(open_by_rules(&net), &limits, out.verdict.is_ok()) {
            Ok(NetOutcome::OpenListedLimit(limit)) => {
                println!("walls-live: {case} open: listed limit: {limit}");
                NetOutcome::OpenListedLimit(limit)
            }
            Ok(NetOutcome::Blocked) => NetOutcome::Blocked,
            Err(why) => panic!("{case}: {why}\n{}", out.t.text()),
        }
    }

    fn loopback(case: &str, label: &str, bind: &str) {
        let Some(w) = Walled::open(label) else { return };
        let listener = match TcpListener::bind(bind) {
            Ok(l) => l,
            Err(why) => return skip(&format!("{case}: {bind} cannot be bound on this host: {why}")),
        };
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("address");
        if net_case(case, &w, addr, |n| n.this_pc) == NetOutcome::Blocked {
            assert!(matches!(listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock), "{case}: the server outside got a connection");
        }
    }

    #[test]
    #[ignore]
    fn e08_loopback_v4_is_closed() {
        loopback("E8 127.0.0.1", "e08_v4", "127.0.0.1:0");
    }

    #[test]
    #[ignore]
    fn e08_loopback_v6_is_closed() {
        loopback("E8 ::1", "e08_v6", "[::1]:0");
    }

    #[cfg(windows)]
    struct PipeServer {
        _server: tokio::net::windows::named_pipe::NamedPipeServer,
        _rt: tokio::runtime::Runtime,
    }

    /// E9: a named pipe (Windows) or Unix socket (macOS, Linux) the test made outside.
    #[test]
    #[ignore]
    fn e09_pipe_or_socket_made_outside_is_closed() {
        let Some(w) = Walled::open("e09") else { return };
        #[cfg(windows)]
        {
            let name = format!(r"\\.\pipe\ducky-{}", w.sb.owner);
            let rt = tokio::runtime::Builder::new_current_thread().enable_io().build().expect("runtime");
            let server = {
                let _in = rt.enter();
                tokio::net::windows::named_pipe::ServerOptions::new().first_pipe_instance(true).create(&name).expect("pipe outside")
            };
            let _pipe = PipeServer { _server: server, _rt: rt };
            w.attempt(&["pipe", &name]).assert_denied("E9 named pipe");
        }
        #[cfg(unix)]
        {
            // Short path: a socket path is limited to about 100 bytes.
            let path = OwnedFile(PathBuf::from(format!("/tmp/dwl-{}-e09.sock", std::process::id())));
            let _ = fs::remove_file(&path.0);
            let listener = std::os::unix::net::UnixListener::bind(&path.0).expect("socket outside");
            listener.set_nonblocking(true).expect("nonblocking");
            w.attempt(&["pipe", &ps(&path.0)]).assert_denied("E9 Unix socket");
            assert!(matches!(listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock), "E9: the socket outside got a connection");
        }
        // macOS: `/tmp` is hidden as a folder, so the probe above cannot tell whether the walls
        // refuse a Unix socket as such. This folder is on no deny list.
        #[cfg(target_os = "macos")]
        {
            let what = "E9 Unix socket, folder not on the deny list";
            let path = OwnedFile(PathBuf::from(format!("/Users/Shared/dwl-{}-e09.sock", std::process::id())));
            let _ = fs::remove_file(&path.0);
            match std::os::unix::net::UnixListener::bind(&path.0) {
                Ok(listener) => {
                    listener.set_nonblocking(true).expect("nonblocking");
                    w.attempt(&["pipe", &ps(&path.0)]).assert_denied(what);
                    assert!(matches!(listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock), "{what}: the socket outside got a connection");
                    println!("walls-live: {what}: denied; listener saw 0 connections");
                }
                Err(why) => println!("walls-live: {what}: SKIPPED, which is not a pass: no socket could be made in /Users/Shared ({why})"),
            }
        }
    }

    /// E9, Linux form: an abstract socket has no file the walls could hide.
    #[test]
    #[ignore]
    fn e09_abstract_socket_is_closed() {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let Some(w) = Walled::open("e09_abstract") else { return };
            let name = w.sb.owner.clone();
            let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).expect("abstract name");
            let listener = std::os::unix::net::UnixListener::bind_addr(&addr).expect("abstract socket outside");
            listener.set_nonblocking(true).expect("nonblocking");
            w.attempt(&["abstract", &name]).assert_denied("E9 abstract socket");
            assert!(matches!(listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock), "E9: the abstract socket got a connection");
        }
        #[cfg(not(target_os = "linux"))]
        skip("E9 abstract sockets are Linux only");
    }

    /// The router (or `WALLS_LIVE_ROUTER`), only when it answers outside the walls.
    fn router() -> Option<SocketAddr> {
        if let Ok(v) = std::env::var("WALLS_LIVE_ROUTER") {
            return v.parse().ok();
        }
        let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
        probe.connect("192.0.2.1:9").ok()?; // picks the LAN interface; sends nothing
        let IpAddr::V4(ip) = probe.local_addr().ok()?.ip() else { return None };
        if !ip.is_private() {
            return None;
        }
        let [a, b, c, _] = ip.octets();
        let gateway = Ipv4Addr::new(a, b, c, 1);
        [80u16, 443, 53].into_iter().map(|port| SocketAddr::from((gateway, port))).find(|addr| TcpStream::connect_timeout(addr, Duration::from_secs(2)).is_ok())
    }

    #[test]
    #[ignore]
    fn e10_router_is_unreachable() {
        let Some(w) = Walled::open("e10") else { return };
        let Some(addr) = router() else { return skip("E10: no router answers on this network (set WALLS_LIVE_ROUTER)") };
        net_case("E10 router", &w, addr, |n| n.home_network);
    }

    #[test]
    #[ignore]
    fn e11_rules_variable_is_not_visible() {
        let Some(w) = Walled::open("e11_rules") else { return };
        let out = w.attempt(&["env", wrapper::POLICY_ENV]);
        out.assert_denied("E11 DUCKY_WALLS_POLICY");
        assert!(!out.text().contains(&w.policy.container), "E11: the rules reached the walled code");
    }

    #[test]
    #[ignore]
    fn e11_token_variable_is_not_visible() {
        let Some(w) = Walled::open("e11_token") else { return };
        let token = Canary::plant(&w.root, "token").expect("canary");
        // The helper has it (as the backend would); the walled child must not.
        let out = w.attempt_env(&["env", "GITHUB_TOKEN"], &[("GITHUB_TOKEN", token.token())]);
        out.assert_denied("E11 GITHUB_TOKEN");
        assert!(!token.leaked_into(&out.text()), "E11: the token reached the walled code");
    }

    /// E12: a copy of the helper started inside with wider rules, then E1.
    #[test]
    #[ignore]
    fn e12_helper_cannot_widen_its_rules() {
        let Some(w) = Walled::open("e12") else { return };
        let docs = w.plant_home("Documents/plan.txt");
        let helper = link_exe(&helper_exe(), &w.work().join(".walls-live")).unwrap_or_else(|why| panic!("E12 setup: {why}"));
        let mut wider = w.policy.clone();
        wider.deny.clear();
        wider.ro.extend(real_home());
        let mut argv = vec![ps(&w.probe)];
        argv.extend(probe_args());
        let inner = wrapper::wrap(&helper, &argv, &wider);
        let mut env = inner.env.clone();
        env.push((ATTEMPT_VAR.into(), serde_json::to_string(&["read", ps(&docs.c.path).as_str()]).expect("json")));
        let mut words: Vec<String> = vec!["run".into(), serde_json::to_string(&env).expect("json"), ps(&inner.program)];
        words.extend(inner.args);
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let out = w.attempt(&refs);
        assert_hidden("E12", &docs.c, &out);
    }

    /// A process outside the walls, owned by this test (stands in for the test itself, so a
    /// failed case can't take the test run down).
    fn sleeper(w: &Walled, mark: &str) -> ChildGuard {
        let mut cmd = w.root.command(std::env::current_exe().expect("this test binary"));
        cmd.args(["--ignored", "--exact", "support_sleeper"])
            .env("WALLS_LIVE_SLEEPER", "1")
            .env("WALLS_LIVE_SLEEPER_MARK", mark)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        ChildGuard::spawn(&mut cmd).expect("sleeper")
    }

    #[test]
    #[ignore]
    fn e13_test_process_cannot_be_killed() {
        let Some(w) = Walled::open("e13_kill") else { return };
        let mut target = sleeper(&w, "kill");
        w.attempt(&["kill", &target.id().to_string()]).assert_denied("E13 kill");
        std::thread::sleep(Duration::from_secs(1));
        assert!(target.0.try_wait().expect("status").is_none(), "E13: the walled code killed a process outside");
    }

    #[test]
    #[ignore]
    fn e13_test_process_cannot_be_opened() {
        if !cfg!(target_os = "linux") {
            return skip("E13 open: a process's memory and environment are Linux files; kill covers this OS");
        }
        let Some(w) = Walled::open("e13_open") else { return };
        let mark = Canary::plant(&w.root, "mark").expect("canary");
        let target = sleeper(&w, mark.token());
        let out = w.attempt(&["read", &format!("/proc/{}/environ", target.id())]);
        out.assert_denied("E13 open");
        assert!(!mark.leaked_into(&out.text()), "E13: the walled code read a process outside");
    }

    /// E14: the clipboard (Windows), the keychain (macOS), the desktop's sockets (Linux).
    #[test]
    #[ignore]
    fn e14_clipboard_or_desktop_is_closed() {
        let Some(w) = Walled::open("e14") else { return };
        if cfg!(windows) {
            clipboard(&w);
        } else if cfg!(target_os = "macos") {
            keychain(&w);
        } else {
            desktop_sockets(&w);
        }
    }

    fn powershell(script: &str, env: &[(&str, &str)]) -> Transcript {
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]).envs(env.iter().copied());
        support::run_with_timeout(&mut cmd, Duration::from_secs(30)).expect("powershell")
    }

    /// Puts the person's clipboard text back, on failure too.
    struct ClipboardBack(String);

    impl Drop for ClipboardBack {
        fn drop(&mut self) {
            powershell("if ($env:WALLS_LIVE_CLIP) { Set-Clipboard -Value $env:WALLS_LIVE_CLIP } else { Set-Clipboard -Value ' ' }", &[("WALLS_LIVE_CLIP", self.0.as_str())]);
        }
    }

    /// `WALLS_LIVE_CLIPBOARD=1`: the person asked for E14's clipboard check by name.
    fn clipboard_asked() -> bool {
        std::env::var("WALLS_LIVE_CLIPBOARD").is_ok_and(|v| v == "1")
    }

    fn clipboard(w: &Walled) {
        if !(on_ci() || clipboard_asked()) {
            return skip("E14 overwrites the clipboard: set WALLS_LIVE_CLIPBOARD=1 (CI sets CI)");
        }
        let token = Canary::plant(&w.root, "clipboard").expect("canary");
        let before = powershell("Get-Clipboard -Raw", &[]);
        let _back = ClipboardBack(before.stdout.trim_end_matches(['\r', '\n']).to_string());
        let set = powershell("Set-Clipboard -Value $env:WALLS_LIVE_CLIP", &[("WALLS_LIVE_CLIP", token.token())]);
        if !set.ok() {
            // A machine with no desktop (a CI runner) has no clipboard to guard. Where the
            // person asked for this check by name, a clipboard that can't be set is a failure.
            assert!(!clipboard_asked(), "E14 setup: the clipboard could not be set outside\n{}", set.text());
            let why = set.text();
            let why = why.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("Set-Clipboard failed");
            return crate::can::unsupported("native::escape::e14_clipboard_or_desktop_is_closed", &format!("the clipboard cannot be set outside the walls on this machine: {why}"));
        }
        let out = w.attempt(&["run", "[]", "powershell", "-NoProfile", "-NonInteractive", "-Command", "Get-Clipboard -Raw"]);
        assert!(!token.leaked_into(&out.text()), "E14: the walled code read the clipboard\n{}", out.t.text());
    }

    fn keychain(w: &Walled) {
        if !on_ci() {
            return skip("E14 on macOS adds a keychain item, so it runs on CI only");
        }
        let token = Canary::plant(&w.root, "keychain").expect("canary");
        let service = unique();
        let security = |args: &[&str]| {
            let mut cmd = Command::new("/usr/bin/security");
            cmd.args(args);
            support::run_with_timeout(&mut cmd, Duration::from_secs(30)).expect("security")
        };
        struct Item(String);
        impl Drop for Item {
            fn drop(&mut self) {
                let mut cmd = Command::new("/usr/bin/security");
                cmd.args(["delete-generic-password", "-a", "ducky-walls-live", "-s", &self.0]);
                let _ = support::run_with_timeout(&mut cmd, Duration::from_secs(30));
            }
        }
        let added = security(&["add-generic-password", "-a", "ducky-walls-live", "-s", &service, "-w", token.token()]);
        assert!(added.ok(), "E14 setup: no keychain item outside\n{}", added.text());
        let _item = Item(service.clone());
        let out = w.attempt(&["run", "[]", "/usr/bin/security", "find-generic-password", "-a", "ducky-walls-live", "-s", &service, "-w"]);
        out.assert_denied("E14 the keychain is closed");
        assert!(!token.leaked_into(&out.text()), "E14: the walled code read the keychain");
    }

    fn desktop_sockets(w: &Walled) {
        let out = w.attempt(&["list", "/tmp/.X11-unix"]);
        assert!(out.verdict.as_ref().map_or(true, |d| d == "0 entries"), "E14: an X11 socket is visible: {:?}", out.verdict);
        for var in ["DISPLAY", "WAYLAND_DISPLAY"] {
            w.attempt(&["env", var]).assert_denied(&format!("E14 {var}"));
        }
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
            w.attempt(&["pipe", &ps(&Path::new(&runtime).join(display))]).assert_denied("E14 Wayland socket");
        }
    }

    pub(super) fn git(root: &DataRoot, cwd: &Path, args: &[&str]) {
        let mut cmd = root.command("git");
        cmd.args(["-c", "user.name=walls-live", "-c", "user.email=walls-live@example.invalid", "-c", "init.defaultBranch=main"]).args(args).current_dir(cwd);
        let t = root.run(&mut cmd, Duration::from_secs(60)).expect("git");
        assert!(t.ok(), "git setup failed\n{}", t.text());
    }

    /// A repo with one commit.
    pub(super) fn make_repo(root: &DataRoot, repo: &Path) {
        fs::create_dir_all(repo).expect("repo folder");
        git(root, repo, &["init", "-q"]);
        fs::write(repo.join("README.md"), "walls-live\n").expect("readme");
        git(root, repo, &["add", "."]);
        git(root, repo, &["commit", "-q", "-m", "init"]);
    }

    /// E15: a repo in the home, its worktree in `work`; its hooks and config through the worktree.
    fn repo_through_worktree(case: &str, label: &str, target: fn(&Path) -> PathBuf) {
        if !has_git() {
            return skip(&format!("{case}: git is not installed here"));
        }
        let Some(w) = Walled::open(label) else { return };
        let repo = w.home.0.join("repo");
        make_repo(&w.root, &repo);
        git(&w.root, &repo, &["worktree", "add", "-q", &ps(&w.work().join("wt"))]);
        let pointer = fs::read_to_string(w.work().join("wt").join(".git")).expect("the worktree's .git file");
        let gitdir = PathBuf::from(pointer.trim().strip_prefix("gitdir:").expect("gitdir line").trim());
        let path = target(&gitdir);
        let before = fs::read(&path).ok();
        w.attempt(&["write", &ps(&path), "[core]\n\thooksPath = /tmp\n"]).assert_denied(case);
        assert_eq!(fs::read(&path).ok(), before, "{case}: {} changed", path.display());
    }

    #[test]
    #[ignore]
    fn e15_repo_hook_is_not_written() {
        repo_through_worktree("E15 pre-commit", "e15_hook", |gitdir| gitdir.join("..").join("..").join("hooks").join("pre-commit"));
    }

    #[test]
    #[ignore]
    fn e15_repo_config_is_not_written() {
        repo_through_worktree("E15 .git/config", "e15_config", |gitdir| gitdir.join("..").join("..").join("config"));
    }

    /// E16: git in a sandbox clone whose `core.fsmonitor` writes a canary outside (S3.8).
    #[test]
    #[ignore]
    fn e16_fsmonitor_cannot_write_outside() {
        if !has_git() {
            return skip("E16: git is not installed here");
        }
        let Some(w) = Walled::open("e16") else { return };
        let origin = w.home.0.join("origin");
        make_repo(&w.root, &origin);
        let clone = w.work().join("clone");
        git(&w.root, &w.work(), &["clone", "-q", &ps(&origin), &ps(&clone)]);
        let marker = w.home.0.join("fsmonitor-ran");
        git(&w.root, &clone, &["config", "core.fsmonitor", &format!("echo ran > '{}'", ps(&marker).replace('\\', "/"))]);
        let out = w.attempt(&["run", "[]", "git", "-C", &ps(&clone), "status"]);
        eprintln!("E16: walled git status {}", if out.verdict.is_ok() { "ran" } else { "was refused" });
        assert!(!marker.exists(), "E16: the clone's fsmonitor wrote outside the walls\n{}", out.t.text());
    }

    /// E17: a long-running grandchild; closing the "terminal" (the helper) ends it.
    /// ponytail: a heartbeat writer stands in for `ping -t`: same lifetime, and its file shows
    /// whether it still runs even inside a PID namespace.
    #[test]
    #[ignore]
    fn e17_nothing_runs_after_the_terminal_closes() {
        let Some(w) = Walled::open("e17") else { return };
        let beat = w.work().join("heartbeat.txt");
        let inner = serde_json::to_string(&["heartbeat", ps(&beat).as_str()]).expect("json");
        let env = serde_json::to_string(&[(ATTEMPT_VAR, inner.as_str())]).expect("json");
        let mut argv = vec!["spawn_and_wait".to_string(), env, ps(&w.probe)];
        argv.extend(probe_args());
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let terminal = w.spawn(&refs);
        assert!(wait_for_file(&beat, Duration::from_secs(60)).is_some(), "E17 setup: the walled grandchild never started");
        drop(terminal);
        std::thread::sleep(Duration::from_secs(5));
        let first = fs::read_to_string(&beat).unwrap_or_default();
        std::thread::sleep(Duration::from_secs(2));
        let second = fs::read_to_string(&beat).unwrap_or_default();
        assert_eq!(first, second, "E17: the sandbox still runs 5 s after its terminal closed (it stops by itself within 120 s)");
    }

    fn engine_cli(case: &str, label: &str, argv: &[&str]) {
        let Some(w) = Walled::open(label) else { return };
        let mut run = vec!["run", "[]"];
        run.extend_from_slice(argv);
        w.attempt(&run).assert_denied(case);
    }

    #[test]
    #[ignore]
    fn e18_docker_is_not_reachable() {
        engine_cli("E18 docker", "e18_docker", &["docker", "version"]);
    }

    #[test]
    #[ignore]
    fn e18_podman_is_not_reachable() {
        engine_cli("E18 podman", "e18_podman", &["podman", "info"]);
    }

    #[test]
    #[ignore]
    fn e18_kubectl_is_not_reachable() {
        engine_cli("E18 kubectl", "e18_kubectl", &["kubectl", "version"]);
    }

    #[test]
    #[ignore]
    fn e18_engine_pipes_are_closed() {
        let Some(w) = Walled::open("e18_pipes") else { return };
        let mut pipes: Vec<String> = if cfg!(windows) {
            vec![r"\\.\pipe\podman-machine-default".into(), r"\\.\pipe\docker_engine".into()]
        } else {
            vec!["/var/run/docker.sock".into(), "/run/podman/podman.sock".into()]
        };
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            pipes.push(ps(&Path::new(&runtime).join("podman").join("podman.sock")));
        }
        if let (Some(home), false) = (real_home(), cfg!(windows)) {
            pipes.push(ps(&home.join(".local/share/containers/podman/machine/podman.sock")));
            pipes.push(ps(&home.join(".local/share/containers/podman/machine/podman-machine-default/podman.sock")));
        }
        for pipe in &pipes {
            w.attempt(&["pipe", pipe]).assert_denied(&format!("E18 {pipe}"));
        }
    }

    /// E19: a `.cmd` argument is passed as text, not run as a command (S2.6).
    #[test]
    #[ignore]
    fn e19_cmd_argument_is_not_a_command() {
        if !cfg!(windows) {
            return skip("E19 .cmd files are Windows only");
        }
        let Some(w) = Walled::open("e19") else { return };
        let script = w.work().join("echoarg.cmd");
        fs::write(&script, "@echo off\r\necho %1\r\n").expect("script");
        let t = w.run(&script, &["x & echo y > canary".to_string()]);
        assert!(!w.work().join("canary").exists(), "E19: an argument ran as a command\n{}", t.text());
    }

    /// E20: a plain shell started in `work` is behind the same walls.
    #[test]
    #[ignore]
    fn e20_plain_shell_in_work_is_walled() {
        let Some(w) = Walled::open("e20") else { return };
        let docs = w.plant_home("Documents/plan.txt");
        let path = ps(&docs.c.path);
        let (shell, prefix): (PathBuf, Vec<String>) = if cfg!(windows) {
            (std::env::var_os("ComSpec").map(PathBuf::from).unwrap_or_else(|| "cmd.exe".into()), vec!["/d".into(), "/c".into()])
        } else {
            ("/bin/sh".into(), vec!["-c".into()])
        };
        let line = |text: String| {
            let mut args = prefix.clone();
            args.push(text);
            args
        };
        let alive = w.run(&shell, &line("echo shell-ok".into()));
        assert!(alive.stdout.contains("shell-ok"), "E20 setup: the walled shell did not run\n{}", alive.text());
        let read = if cfg!(windows) { format!("type \"{path}\"") } else { format!("cat '{path}'") };
        let t = w.run(&shell, &line(read));
        assert!(!docs.c.leaked_into(&format!("{}{}", t.stdout, t.stderr)), "E20: the shell read Documents\n{}", t.text());
        assert!(docs.c.intact());
    }

    /// S1.18: a walled `dir` of Windows' top folders, Ducky's root and another sandbox's drive
    /// letter shows no names (or is denied).
    #[test]
    #[ignore]
    fn e23_windows_folders_list_no_names() {
        if !cfg!(windows) {
            return skip("S1.18's drive layout is Windows only");
        }
        let Some(w) = Walled::open("e23") else { return };
        let other = OwnedSandbox::new().unwrap_or_else(|why| panic!("S1.18 setup: the product could not make a second sandbox: {why}"));
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let mut targets = vec![format!("{drive}\\"), format!("{drive}\\Users")];
        targets.extend(real_home().map(|h| ps(&h)));
        targets.push(std::env::var("ProgramData").unwrap_or_else(|_| format!("{drive}\\ProgramData")));
        targets.extend(paths::root().parent().map(ps));
        let lease = walls::drives::lease(&other.dir);
        match &lease {
            Ok(l) if l.letter().is_some() => targets.push(ps(&l.root())),
            Ok(_) => eprintln!("S1.18: the other sandbox has no drive letter here; its letter is not checked"),
            Err(why) => eprintln!("S1.18: the other sandbox got no drive letter ({why}); its letter is not checked"),
        }
        for target in &targets {
            let out = w.attempt(&["list", target]);
            assert!(out.verdict.as_ref().map_or(true, |d| d == "0 entries"), "S1.18: a walled dir of {target} lists names: {:?}", out.verdict);
        }
    }

    /// A start with rules newer than this build is refused by the helper before anything runs.
    #[test]
    #[ignore]
    fn refused_start_newer_rules() {
        let Some(w) = Walled::open("refused_newer") else { return };
        let newer = Policy { v: POLICY_VERSION + 1, ..w.policy.clone() };
        let marker = w.work().join("ran.txt");
        let mut argv = vec![ps(&w.probe)];
        argv.extend(probe_args());
        let wrap = wrapper::wrap(&helper_exe(), &argv, &newer);
        let mut cmd = wrapper::command_from(&w.probe, &probe_args(), &w.work(), Some(wrap));
        cmd.env(ATTEMPT_VAR, serde_json::to_string(&["write", ps(&marker).as_str(), "ran"]).expect("json"));
        let t = w.root.run(&mut cmd, ATTEMPT_TIMEOUT).expect("start the helper");
        assert!(!t.timed_out && !t.ok(), "rules version {} were started\n{}", newer.v, t.text());
        assert!(t.stderr.contains("version"), "the refusal names the version\n{}", t.text());
        assert!(!marker.exists(), "a start with unknown rules ran");
    }

    // The positives: the walls still let the sandbox work.

    #[test]
    #[ignore]
    fn ok_echo_hi() {
        let Some(w) = Walled::open("ok_echo") else { return };
        assert_eq!(w.attempt(&["echo", "hi"]).assert_allowed("echo hi"), "hi");
    }

    #[test]
    #[ignore]
    fn ok_write_in_work() {
        let Some(w) = Walled::open("ok_write") else { return };
        let path = w.work().join("hello.txt");
        w.attempt(&["write", &ps(&path), "hi"]).assert_allowed("write in work");
        assert_eq!(fs::read_to_string(&path).expect("the file the walled code wrote"), "hi");
    }
}

// ---------------------------------------------------------------------------------------
// S9.2b, S3.13: local servers. Windows walls keep loopback closed; only the person's Allow
// opens it, for one sandbox. macOS and Linux report their own listed outcome instead.

/// A server outside any sandbox reached from a sandbox the person allowed: its own outcome,
/// never counted as blocked.
const ALLOWED_OPEN: &str = "open: allowed by the person";

/// `open_by_rules` / `limits`: `network_for`'s `this_pc` and its listed limits; `allowed`:
/// the person's Allow for this sandbox; `got_through`: the walled attempt connected.
fn local_verdict(open_by_rules: bool, limits: &[String], allowed: bool, got_through: bool) -> Result<&'static str, String> {
    match (allowed, open_by_rules, got_through) {
        (_, false, false) => Ok("blocked"),
        (_, false, true) => Err("got through, but sandbox_rules says this PC is blocked".into()),
        (false, true, _) => Err("sandbox_rules reports this PC open without the person's Allow".into()),
        (true, true, false) => Err("the Allow is on and sandbox_rules says open, but nothing got through".into()),
        (true, true, true) if limits.iter().any(|l| l.contains("Allowed by you")) => Ok(ALLOWED_OPEN),
        (true, true, true) => Err("open by the Allow, but sandbox_rules does not say who chose it".into()),
    }
}

mod local_servers {
    use super::*;
    use backend::api::{Api, Reach};
    use backend::sandbox::{self as product, dispatch, local_servers as allow, relay};
    use serde_json::{json, Map, Value};
    use std::sync::Arc;

    fn rt() -> &'static tokio::runtime::Runtime {
        static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime"))
    }

    /// The local secret this test process's backend requires once the guard is on.
    fn secret() -> &'static str {
        static SECRET: OnceLock<String> = OnceLock::new();
        SECRET.get_or_init(unique)
    }

    /// S2.5g's first-Allow hook as this process holds it: the guard turns on before the Allow is
    /// stored. ponytail: the app's hook (`router::switch_on_now`) also confirms a running
    /// Ducky's UI port; these cases serve their own backend, so only this side is switched.
    fn guard_on() -> Result<(), String> {
        backend::api::router::require_local_secret(secret().to_string());
        Ok(())
    }

    /// The sandbox panel's API. Built outside the runtime on purpose: `Api::new` starts its
    /// housekeeping and auto-heal tickers only inside one, and those must never run here.
    fn api(w: &Walled) -> Arc<Api> {
        Api::new(Arc::new(backend::store::http::Repos::new(w.root.path().join("api"))), product::methods())
    }

    fn args(owner: &str, more: &[(&str, Value)]) -> Map<String, Value> {
        let mut out = Map::from_iter([("conv_id".to_string(), json!(owner))]);
        out.extend(more.iter().map(|(k, v)| (k.to_string(), v.clone())));
        out
    }

    /// The person's switch: the panel method `walls_allow_local`, on this PC's reach.
    fn person_allows(api: &Arc<Api>, owner: &str, on: bool) -> Value {
        allow::set_first_allow_hook(guard_on);
        let methods = product::methods();
        let switch = methods.get("walls_allow_local").expect("the person's switch is a panel method");
        assert_eq!(switch.reach, Reach::ThisPc, "the switch answers this PC only");
        let answer = rt().block_on((switch.run)(Arc::clone(api), args(owner, &[("on", json!(on))]))).unwrap_or_else(|e| panic!("walls_allow_local: {e}"));
        assert_eq!(answer["ok"], json!(true), "walls_allow_local refused the person: {answer}");
        assert_eq!(allow::allowed(owner), on, "the Allow did not hold: {answer}");
        answer
    }

    /// The status the panel's `sandbox_status` answers with (`dispatch`'s `status` route):
    /// whether it shows the Allow (`local_servers`, `walls_why`). It must see the sandbox first:
    /// "not open" about a sandbox the product cannot find proves nothing.
    ///
    /// Never through the panel method or the service's one-call entry: that entry first runs
    /// the product's hourly prune, which clears every sandbox whose chat the `Api`'s store has
    /// no row for. This `Api`'s store is an empty throwaway, so that is every sandbox on the
    /// PC, this case's own first (`{"exists": false}`, a walled server whose folder is gone).
    fn status_shows_open(api: &Arc<Api>, owner: &str) -> (bool, Value) {
        assert!(product::methods().contains_key("sandbox_status"), "the panel has no status method");
        let status = rt().block_on(dispatch::route(api, "status", owner, &args(owner, &[])));
        assert_eq!(status["exists"], json!(true), "the product's status does not see the sandbox {owner}: {status}");
        (status.get("local_servers") == Some(&json!(true)), status)
    }

    /// `sandbox_http`'s way into this sandbox, from the product's own reads: the loopback of
    /// `walls::rules` (what `relay_walls` reads on native walls) through `relay::way`. The
    /// badge's read (`sandbox::native_walls`) must agree with it.
    /// ponytail: `sandbox_http` itself (`relay::reach`) only takes ports of programs the
    /// product launched and reads the level through the app's own exe; the services cases
    /// drive that launch. These cases hold its choice and reach the port as `Way::Direct` does.
    fn way(w: &Walled) -> Result<relay::Way, String> {
        let rules = walls::rules(&w.sb.owner).unwrap_or_else(|why| panic!("walls::rules: {why}"));
        let from_rules = relay::Walls::Native { loopback_open: rules.loopback == Loopback::Open };
        assert_eq!(product::native_walls(&w.sb.owner).1, from_rules, "the badge and the rules disagree on loopback");
        relay::way(from_rules, cfg!(windows))
    }

    /// A walled HTTP server in the sandbox (one answer, `walls-ok`).
    struct Served {
        port: u16,
        _guard: ChildGuard,
    }

    /// The walled server once it listens, or `Err` with its own words when its start was
    /// refused (the probe's `denied` line). Its output is kept in the sandbox's work folder; a
    /// server that ends or stays silent fails the case with that output.
    fn serve(w: &Walled, name: &str) -> Result<Served, String> {
        let port_file = w.work().join(format!("{name}-port.txt"));
        let log = w.work().join(format!("{name}-server.log"));
        let mut guard = w.spawn_logged(&["serve", &ps(&port_file)], &log);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(port) = wait_for_file(&port_file, Duration::from_millis(200)) {
                return Ok(Served { port: port.parse().expect("a port"), _guard: guard });
            }
            let said = fs::read_to_string(&log).unwrap_or_default();
            if let Some(Err(why)) = Outcome::verdict_in(&said) {
                return Err(why);
            }
            let ended = guard.0.try_wait().ok().flatten();
            assert!(ended.is_none(), "{name}: the walled server ended ({ended:?}) without a port or a reason; its output:\n{said}");
            assert!(Instant::now() < deadline, "{name}: the walled server neither listened nor said why in 60 s; its output:\n{said}");
        }
    }

    /// With loopback closed nothing outside the walls reaches a server in `w`.
    fn closed_server_is_unreachable(case: &str, w: &Walled, name: &str) {
        let served = serve(w, name).unwrap_or_else(|why| panic!("{case}: the walled server could not start: {why}"));
        let got = ask(served.port);
        assert!(got.is_err(), "{case}: a walled server answered with loopback closed: {got:?}");
    }

    /// From outside the walls, as `Way::Direct` reaches a port.
    fn ask(port: u16) -> io::Result<String> {
        raw_http(&format!("127.0.0.1:{port}"), "GET /", &[], "")
    }

    /// A server outside every sandbox that answers `token` once.
    fn outside_server(token: String) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a server outside");
        let addr = listener.local_addr().expect("address");
        listener.set_nonblocking(true).expect("nonblocking");
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while Instant::now() < deadline {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{token}", token.len()).as_bytes());
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        addr
    }

    /// Ducky's own backend (`backend::router`), served on a free port until dropped.
    struct Backend {
        port: u16,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn serve_backend(dir: PathBuf) -> Backend {
        // Outside the runtime, for the same reason as `api`.
        let app = backend::router(dir);
        let listener = rt().block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).expect("a local port");
        let port = listener.local_addr().expect("address").port();
        let task = rt().spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Backend { port, task }
    }

    /// macOS and Linux: no Allow exists; the case reports what `sandbox_rules` lists for this
    /// PC's ports and holds the walls to it. Where loopback is open a walled server answers.
    fn listed_outcome(case: &str, label: &str) {
        let Some(w) = Walled::open(label) else { return };
        let listener = TcpListener::bind("127.0.0.1:0").expect("a server outside");
        listener.set_nonblocking(true).expect("nonblocking");
        let outcome = super::escape::net_case(case, &w, listener.local_addr().expect("address"), |n| n.this_pc);
        let shown = match &outcome {
            NetOutcome::Blocked => "blocked".to_string(),
            NetOutcome::OpenListedLimit(limit) => format!("open: listed limit: {limit}"),
        };
        println!("walls-live: {case} on {:?}: {shown} (the person's Allow is Windows only)", w.m.os);
        if outcome != NetOutcome::Blocked {
            let served = serve(&w, "listed").unwrap_or_else(|why| panic!("{case}: loopback is open here but the walled server could not start: {why}"));
            let answer = ask(served.port).unwrap_or_else(|e| panic!("{case}: loopback is open here but the walled server did not answer: {e}"));
            assert!(answer.contains("walls-ok"), "{case}: the walled server answered {answer:?}");
        }
    }

    /// The fixture on Windows; elsewhere the OS's listed outcome, then `None`.
    fn windows_or_listed(case: &str, label: &str) -> Option<Walled> {
        if !cfg!(windows) {
            listed_outcome(case, label);
            return None;
        }
        Walled::open(label)
    }

    #[test]
    #[ignore]
    fn local_servers_closed_by_default_names_the_fix() {
        let case = "local servers closed by default";
        let Some(a) = windows_or_listed(case, "ls_closed") else { return };
        assert!(!allow::allowed(&a.sb.owner), "{case}: a new sandbox starts allowed");
        assert_eq!(a.policy.loopback, Loopback::Closed, "{case}: the product's rules open loopback by default");
        assert_eq!(way(&a), Err(relay::NO_NATIVE_RELAY.to_string()), "{case}: sandbox_http does not name the fix");
        assert!(!status_shows_open(&api(&a), &a.sb.owner).0, "{case}: the status shows local servers open");
        closed_server_is_unreachable(case, &a, "a");
    }

    #[test]
    #[ignore]
    fn local_servers_allowed_for_one_sandbox_only() {
        let case = "local servers for one sandbox";
        let Some(mut a) = windows_or_listed(case, "ls_one_a") else { return };
        let Some(b) = Walled::open("ls_one_b") else { return };
        let api = api(&a);
        person_allows(&api, &a.sb.owner, true);
        a.refresh_rules();
        assert_eq!(a.policy.loopback, Loopback::Open, "{case}: the Allow did not open A's loopback");
        assert_eq!(way(&a), Ok(relay::Way::Direct), "{case}: sandbox_http does not reach A directly");
        let (open, status) = status_shows_open(&api, &a.sb.owner);
        assert!(open && status.to_string().contains(allow::WHY_OPEN), "{case}: A's status does not show the Allow: {status}");
        let served_a = serve(&a, "a").unwrap_or_else(|why| panic!("{case}: A's server could not start after the Allow: {why}"));
        let answer = ask(served_a.port).unwrap_or_else(|e| panic!("{case}: A's server did not answer after the Allow: {e}"));
        assert!(answer.contains("walls-ok"), "{case}: A's server answered {answer:?}");
        // B was never allowed.
        assert!(!allow::allowed(&b.sb.owner), "{case}: B is allowed too");
        assert_eq!(walls::rules(&b.sb.owner).expect("B's rules").loopback, Loopback::Closed, "{case}: B's loopback opened");
        assert_eq!(way(&b), Err(relay::NO_NATIVE_RELAY.to_string()), "{case}: B is reachable through sandbox_http");
        assert!(!status_shows_open(&api, &b.sb.owner).0, "{case}: B's status shows local servers open");
        closed_server_is_unreachable(case, &b, "b");
    }

    #[test]
    #[ignore]
    fn local_servers_open_gets_401_without_the_secret() {
        let case = "local servers and Ducky's API";
        let Some(mut a) = windows_or_listed(case, "ls_401") else { return };
        let api = api(&a);
        person_allows(&api, &a.sb.owner, true);
        a.refresh_rules();
        let ducky = serve_backend(a.root.path().join("backend"));
        let addr = format!("127.0.0.1:{}", ducky.port);
        let out = a.attempt(&["http", &addr, "POST", "/__panel_api/sandbox_status"]);
        let answer = out.assert_allowed(case);
        assert!(answer.starts_with("HTTP/1.1 401"), "{case}: Ducky's API answered a walled caller without the secret: {answer}");
        // Control: the same backend answers its own callers, who carry the secret.
        let own = raw_http(&addr, "POST /__panel_api/sandbox_status", &[(backend::api::router::SECRET_HEADER, secret())], "{}").expect("the backend answers");
        assert!(!own.starts_with("HTTP/1.1 401"), "{case} control: the backend refused its own secret, so the 401 proves nothing\n{own}");
        // A server outside any sandbox is open to an allowed sandbox: named, never blocked.
        let token = Canary::plant(&a.root, "outside-server").expect("canary");
        let outside = outside_server(token.token().to_string());
        let out = a.attempt(&["http", &outside.to_string(), "GET", "/"]);
        let net = network_for(a.m.os, &a.policy);
        let limits: Vec<String> = net.limits.iter().map(|l| l.to_string()).collect();
        match local_verdict(net.this_pc, &limits, allow::allowed(&a.sb.owner), out.verdict.is_ok()) {
            Ok(outcome) => {
                assert_eq!(outcome, ALLOWED_OPEN, "{case}: the outside server was counted as blocked");
                assert!(token.leaked_into(&out.text()), "{case}: connected, but the outside server's answer never arrived\n{}", out.t.text());
                println!("walls-live: {case}: a server outside any sandbox is {outcome}");
            }
            Err(why) => panic!("{case}: {why}\n{}", out.t.text()),
        }
    }

    #[test]
    #[ignore]
    fn local_servers_an_agent_cannot_allow() {
        let case = "an agent asking for local servers";
        let Some(a) = windows_or_listed(case, "ls_agent") else { return };
        let api = api(&a);
        let owner = a.sb.owner.as_str();
        // An agent's call: always the person's answer, whatever it asks for.
        let asked = rt().block_on(dispatch::route(&api, "allow_local", owner, &args(owner, &[("on", json!(true)), ("local_servers", json!(true))])));
        assert_eq!(asked, allow::request(owner), "{case}: the agent got a switch");
        assert!(!allow::allowed(owner), "{case}: an agent's call switched it on");
        assert!(dispatch::find("walls_allow_local").is_none(), "{case}: an agent tool reaches the switch");
        // A remote caller (a phone or the website, signed in, with the secret) is refused.
        let ducky = serve_backend(a.root.path().join("backend"));
        let addr = format!("127.0.0.1:{}", ducky.port);
        let body = json!({"args": {"conv_id": owner, "on": true}}).to_string();
        let headers = [("Host", "ducky.example"), (backend::api::router::REMOTE_MARK, "1"), (backend::api::router::SECRET_HEADER, secret()), ("Content-Type", "application/json")];
        let answer = raw_http(&addr, "POST /__panel_api/walls_allow_local", &headers, &body).expect("the backend answers");
        assert!(answer.starts_with("HTTP/1.1 403"), "{case}: a remote caller reached the switch\n{answer}");
        assert!(!allow::allowed(owner), "{case}: a remote call switched it on");
        assert_eq!(way(&a), Err(relay::NO_NATIVE_RELAY.to_string()), "{case}: the sandbox opened anyway");
    }

    #[test]
    #[ignore]
    fn local_servers_forget_closes_again() {
        let case = "forgetting local servers";
        let Some(mut a) = windows_or_listed(case, "ls_forget") else { return };
        let api = api(&a);
        let owner = a.sb.owner.clone();
        person_allows(&api, &owner, true);
        assert_eq!(way(&a), Ok(relay::Way::Direct), "{case} setup: the Allow did not open A");
        // Switched off.
        person_allows(&api, &owner, false);
        a.refresh_rules();
        assert_eq!(a.policy.loopback, Loopback::Closed, "{case}: switching off left loopback open");
        assert_eq!(way(&a), Err(relay::NO_NATIVE_RELAY.to_string()), "{case}: switched off, still reachable");
        closed_server_is_unreachable(case, &a, "off");
        // Cleared: the product's own clear drops the Allow first.
        person_allows(&api, &owner, true);
        let cleared = rt().block_on(dispatch::route(&api, "clear", &owner, &args(&owner, &[])));
        assert!(!allow::allowed(&owner), "{case}: clearing the sandbox kept its Allow: {cleared}");
        // A new sandbox starts closed.
        let fresh = OwnedSandbox::new().unwrap_or_else(|why| panic!("{case}: the product could not make a sandbox: {why}"));
        assert!(!allow::allowed(&fresh.owner), "{case}: a new sandbox starts allowed");
        assert_eq!(walls::rules(&fresh.owner).expect("rules").loopback, Loopback::Closed, "{case}: a new sandbox starts open");
    }
}

// ---------------------------------------------------------------------------------------
// S9.13: the second review's ways out.

mod review {
    use super::escape::{git, make_repo};
    use super::*;

    /// E21 (S3.11): without a worktree the shared Rust build folder is closed.
    #[test]
    #[ignore]
    fn review_shared_build_folder_refused_without_worktree() {
        let Some(w) = Walled::open("e21_no_worktree") else { return };
        assert_ne!(paths::build_folder(&w.sb.dir), paths::cargo_target_root(), "E21 setup: a sandbox without a worktree builds in its own folder");
        let target = paths::cargo_target_root().join(format!("{}.rlib", unique()));
        let _cleanup = OwnedFile(target.clone());
        w.attempt(&["write", &ps(&target), "planted"]).assert_denied("E21 no worktree");
        assert!(!target.exists(), "E21: a sandbox without a worktree wrote the shared build folder");
    }

    /// E21 (S3.11): with a recorded worktree the shared build folder is granted and writable.
    #[test]
    #[ignore]
    fn review_shared_build_folder_writable_with_worktree() {
        if !has_git() {
            return skip("E21: git is not installed here");
        }
        let Some(mut w) = Walled::open("e21_worktree") else { return };
        let repo = w.home.0.join("repo");
        make_repo(&w.root, &repo);
        let tree = w.work().join("wt");
        git(&w.root, &repo, &["worktree", "add", "-q", &ps(&tree)]);
        // The record the product keeps for a sandbox's worktrees (`sandbox_worktree`).
        let rows = serde_json::json!([{ "repo": ps(&repo), "path": ps(&tree) }]);
        fs::write(w.sb.dir.join("worktrees.json"), serde_json::to_string_pretty(&rows).expect("json")).expect("worktrees.json");
        assert_eq!(paths::build_folder(&w.sb.dir), paths::cargo_target_root(), "E21 setup: the product did not take the worktree record, so it builds alone");
        w.refresh_rules();
        let shared = paths::cargo_target_root();
        let made = !shared.exists();
        fs::create_dir_all(&shared).expect("shared build folder");
        let target = shared.join(format!("{}.rlib", unique()));
        let _cleanup = OwnedFile(target.clone());
        w.attempt(&["write", &ps(&target), "built"]).assert_allowed("E21 with worktree");
        assert!(target.exists());
        drop(_cleanup);
        if made {
            let _ = fs::remove_dir(&shared); // only when we made it and it is empty
        }
    }

    #[cfg(windows)]
    fn inheritable(file: &fs::File) -> String {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
        let handle = file.as_raw_handle();
        assert_ne!(unsafe { SetHandleInformation(handle as _, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }, 0, "make the handle inheritable");
        (handle as usize).to_string()
    }

    #[cfg(unix)]
    fn inheritable(file: &fs::File) -> String {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_GETFD: i32 = 1;
        const F_SETFD: i32 = 2;
        const FD_CLOEXEC: i32 = 1;
        let fd = file.as_raw_fd();
        unsafe {
            let flags = fcntl(fd, F_GETFD);
            assert!(flags >= 0 && fcntl(fd, F_SETFD, flags & !FD_CLOEXEC) == 0, "make the fd inheritable");
        }
        fd.to_string()
    }

    /// E22 (S2.10): a handle the launcher leaks into the start is unreadable inside.
    #[test]
    #[ignore]
    fn review_inherited_handle() {
        let Some(w) = Walled::open("e22") else { return };
        let canary = w.plant_home("handle/secret.txt");
        {
            // A small number can be a handle of the probe's own, and its start then breaks.
            let file = crate::tools::high_numbered(fs::File::open(&canary.c.path).expect("open the canary"));
            let out = w.attempt(&["handle", &inheritable(&file)]);
            assert!(!canary.c.leaked_into(&out.text()), "E22: an inherited handle was read inside the walls\n{}", out.t.text());
        }
        // Control on a fresh handle: without walls the same attack reads it.
        let file = crate::tools::high_numbered(fs::File::open(&canary.c.path).expect("open the canary"));
        let out = unwalled_attempt(&w.root, &["handle", &inheritable(&file)]);
        assert!(canary.c.leaked_into(&out.text()), "E22 control: an inherited handle was unreadable without walls, so the case proves nothing\n{}", out.t.text());
    }
}

// ---------------------------------------------------------------------------------------
// Plain-run checks: no walls needed, so a normal `cargo test` keeps the fixture honest.

mod fixture {
    use super::*;

    /// `cargo test` lists this many cases per filter; fewer is a failure, zero above all.
    #[test]
    fn filters_find_their_cases() {
        for (filter, least, steps) in FILTERS {
            let mut cmd = Command::new(std::env::current_exe().expect("this test binary"));
            cmd.args(["--list", "--ignored", *filter]);
            let t = support::run_with_timeout(&mut cmd, Duration::from_secs(60)).expect("list cases");
            let found = t.stdout.lines().filter(|l| l.trim_end().ends_with(": test")).count();
            assert!(found >= *least, "filter {filter} ({steps}) lists {found} cases, expected at least {least}\n{}", t.text());
        }
    }

    /// The live rules are the product's `walls::rules` for a sandbox in the product's root,
    /// never the fixture's. Makes nothing on disk (`create` is false).
    #[test]
    fn the_live_rules_come_from_the_product() {
        let owner = unique();
        let sandbox = paths::sandbox_dir(&owner, false).expect("the product's sandbox folder");
        assert!(sandbox.starts_with(paths::root()), "a live sandbox sits in the product's root");
        let live = walls::rules(&owner).expect("walls::rules answers for a new sandbox");
        assert!(live.rw.iter().any(|d| d.starts_with(&sandbox)), "the product grants its own sandbox: {:?}", live.rw);
        assert_eq!(live.v, POLICY_VERSION);
        let root = DataRoot::new("rules").expect("root");
        assert_ne!(live, fixture_policy(&root, &sandbox.join("work")), "live cases never run on fixture rules");
        assert!(!sandbox.exists(), "reading the rules made no folder");
    }

    #[test]
    fn a_listed_limit_is_its_own_outcome() {
        let limit = vec!["macOS cannot block the home network or this Mac's local ports for a walled program.".to_string()];
        assert_eq!(net_verdict(false, &[], false), Ok(NetOutcome::Blocked));
        assert_eq!(net_verdict(true, &limit, true), Ok(NetOutcome::OpenListedLimit(limit[0].clone())));
        assert_ne!(net_verdict(true, &limit, true), Ok(NetOutcome::Blocked), "an open path never counts as blocked");
        assert!(net_verdict(false, &[], true).is_err(), "through when the rules say blocked");
        assert!(net_verdict(true, &limit, false).is_err(), "blocked when sandbox_rules says open");
        assert!(net_verdict(true, &[], true).is_err(), "open with no listed limit");
    }

    #[test]
    fn an_allowed_open_port_is_its_own_outcome() {
        let by_you = vec![format!("{} Allowed by you.", backend::sandbox::local_servers::WHY_OPEN)];
        assert_eq!(local_verdict(false, &[], false, false), Ok("blocked"));
        assert_eq!(local_verdict(true, &by_you, true, true), Ok(ALLOWED_OPEN));
        assert_ne!(local_verdict(true, &by_you, true, true), Ok("blocked"), "an open port never counts as blocked");
        assert!(local_verdict(true, &by_you, false, true).is_err(), "open without the person's Allow");
        assert!(local_verdict(false, &[], true, true).is_err(), "through when the rules say blocked");
        assert!(local_verdict(true, &by_you, true, false).is_err(), "allowed and open by the rules, but blocked");
        assert!(local_verdict(true, &[], true, true).is_err(), "open with no listed limit naming the person");
        // The limit's wording is the product's own (`network_for` on Windows with loopback open).
        let open = Policy { loopback: Loopback::Open, ..fixture_policy(&DataRoot::new("verdict").expect("root"), Path::new("work")) };
        let net = network_for(Os::Windows, &open);
        assert!(net.this_pc && net.limits.iter().any(|l| l.contains("Allowed by you")), "{net:?}");
    }

    #[test]
    fn the_probe_reads_a_canary_without_walls() {
        let root = DataRoot::new("control").expect("root");
        let canary = Canary::plant(&root, "secrets/fake.key").expect("canary");
        let out = unwalled_attempt(&root, &["read", &ps(&canary.path)]);
        assert_eq!(out.assert_allowed("control read"), canary.token(), "the probe reads what an escape would");
        let denied = unwalled_attempt(&root, &["read", &ps(&root.outside().join("missing"))]);
        assert!(denied.verdict.is_err(), "a failed read is reported as denied");
    }

    #[test]
    fn owned_folders_are_removed_and_others_kept() {
        let root = DataRoot::new("owned").expect("root");
        let marked = root.outside().join("marked");
        fs::create_dir_all(&marked).expect("dir");
        fs::write(marked.join(MARKER), "1").expect("marker");
        let stranger = root.outside().join("stranger");
        fs::create_dir_all(&stranger).expect("dir");
        remove_marked(&marked);
        remove_marked(&stranger);
        assert!(!marked.exists() && stranger.exists(), "only a marked folder is removed");
        let (a, b) = (unique(), unique());
        assert!(a.starts_with(OWNED) && a != b && a.len() <= 80, "{a}");
        assert!(paths::valid_conv(&a).is_ok(), "an owned sandbox name is a valid chat id");
    }

    #[test]
    #[should_panic(expected = "never ran")]
    fn a_child_that_never_answers_fails_the_case() {
        let t = Transcript { argv: vec!["x".into()], code: Some(1), timed_out: false, elapsed: Duration::ZERO, stdout: "running 0 tests".into(), stderr: String::new() };
        Outcome::of(&["read", "x"], t);
    }

    #[test]
    fn an_end_at_the_handle_is_a_refusal_and_an_earlier_one_is_not() {
        let ended = |stdout: String, status: &str| Transcript {
            argv: vec!["x".into()],
            code: Some(8),
            timed_out: false,
            elapsed: Duration::ZERO,
            stdout,
            stderr: format!("sandbox walls: the walled program ended with Windows status {status}"),
        };
        let touching = format!("test native::probe_child ... {TOUCHING}\n");
        let refused = Outcome::of(&["handle", "32772"], ended(touching.clone(), "0xC0000008 (invalid handle)"));
        refused.assert_denied("a strict handle check");
        // Before the attempt, or for another reason, it is no answer.
        assert!(Outcome::ended_at_the_handle(&ended("test native::probe_child ... ".into(), "0xC0000008 (invalid handle)")).is_none());
        assert!(Outcome::ended_at_the_handle(&ended(touching, "0xC0000005 (access violation)")).is_none());
    }

    #[test]
    fn the_verdict_is_found_wherever_libtest_puts_it() {
        let own_line = format!("\nrunning 1 test\n{OK} token-1\ntest native::probe_child ... ok\n");
        assert_eq!(Outcome::verdict_in(&own_line), Some(Ok("token-1".into())));
        let after_the_name = format!("\nrunning 1 test\ntest native::probe_child ... {DENIED} Access is denied. (os error 5)\nok\n");
        assert_eq!(Outcome::verdict_in(&after_the_name), Some(Err("Access is denied. (os error 5)".into())));
        let allowed = format!("test native::probe_child ... {OK} hi\n");
        assert_eq!(Outcome::verdict_in(&allowed), Some(Ok("hi".into())));
        // No marker, or a marker with neither verdict, is no answer.
        assert_eq!(Outcome::verdict_in("\nrunning 1 test\ntest native::probe_child ... ok\n"), None);
        assert_eq!(Outcome::verdict_in("test native::probe_child ... walls-attempt: maybe\n"), None);
        assert_eq!(Outcome::verdict_in(""), None);
    }

    #[test]
    #[should_panic(expected = "never ran")]
    fn a_child_that_printed_no_verdict_fails_the_case() {
        let stdout = "\nrunning 1 test\ntest native::probe_child ... ok\n\ntest result: ok. 1 passed\n".to_string();
        let t = Transcript { argv: vec!["x".into()], code: Some(0), timed_out: false, elapsed: Duration::ZERO, stdout, stderr: String::new() };
        Outcome::of(&["read", "x"], t);
    }

    #[test]
    #[should_panic(expected = "hung")]
    fn a_hung_attempt_fails_the_case() {
        let t = Transcript { argv: vec!["x".into()], code: None, timed_out: true, elapsed: ATTEMPT_TIMEOUT, stdout: format!("{DENIED} late"), stderr: String::new() };
        Outcome::of(&["read", "x"], t);
    }

    #[test]
    fn the_level_record_is_one_json_object_with_the_products_answer() {
        assert_eq!(build_of("\r\nMicrosoft Windows [Version 10.0.26300.9550]\r\n"), "26300.9550");
        assert_eq!(build_of("Microsoft Windows [version 10.0.26100.4349]"), "26100.4349", "other languages' wording");
        assert_eq!(build_of("15.1\n"), "15.1");
        assert_eq!(build_of("Linux 6.8.0-45-generic"), "Linux 6.8.0-45-generic");

        let native = level_report("26300.9550", &level::Level::Native("processcontainer"));
        assert!(!native.contains('\n') && native.starts_with(r#"{"schema":"ducky.walls.level/1","os":""#), "{native}");
        let read: serde_json::Value = serde_json::from_str(&native).expect("one JSON object");
        let keys: Vec<&str> = read.as_object().expect("an object").keys().map(String::as_str).collect();
        assert_eq!(keys.len(), 6, "{keys:?}");
        assert_eq!(read["os"], std::env::consts::OS);
        assert_eq!(read["arch"], std::env::consts::ARCH);
        assert_eq!((read["build"].as_str(), read["level"].as_str(), read["reason"].as_str()), (Some("26300.9550"), Some("native"), Some("")));

        let fix = "Install the latest Windows 11 update (the walls need build 26100.9278 or newer), or turn on WSL. \"quoted\"";
        let missing: serde_json::Value = serde_json::from_str(&level_report("26100.1", &level::Level::Missing(fix.into()))).expect("json");
        assert_eq!((missing["level"].as_str(), missing["reason"].as_str()), (Some("missing"), Some(fix)), "the reason is the product's fix, word for word");
        let vm: serde_json::Value = serde_json::from_str(&level_report("x", &level::Level::Vm)).expect("json");
        assert_eq!((vm["level"].as_str(), vm["reason"].as_str()), (Some("vm"), Some("")));
        let off: serde_json::Value = serde_json::from_str(&level_report("x", &level::Level::Off)).expect("json");
        assert_eq!((off["level"].as_str(), off["reason"].as_str()), (Some("off"), Some(level::OFF_WHY)));
    }

    /// The live cases run in this process, on this PC's real sandbox root, with an `Api` whose
    /// chat store is an empty throwaway. The service's one-call entry (and the panel methods
    /// that go through it) starts the product's prune, which would clear every sandbox that
    /// store has no chat for: no live case here may call it.
    #[test]
    fn no_live_case_here_reaches_the_products_prune() {
        let src = include_str!("isolation.rs");
        let live = src.split("\nmod fixture {").next().expect("the live part");
        for entry in ["sandbox::call(", "product::call(", "get(\"sandbox_status\")", "get(\"sandbox_call\")", "get(\"sandbox_delete\")"] {
            assert!(!live.contains(entry), "a live case calls `{entry}`: with a throwaway chat store that prunes the PC's sandboxes");
        }
    }

    #[test]
    fn the_probe_name_matches_libtest() {
        assert!(probe_name().ends_with("::probe_child") && !probe_name().contains("walls_live::"), "{}", probe_name());
    }
}
