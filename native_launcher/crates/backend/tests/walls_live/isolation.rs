//! Native isolation cases: escape attempts E1–E22, the walls level report and the
//! refusal path, against the walls interface in `backend::sandbox::walls`.
//!
//! Specification: S9.2 (escapes on this PC), S9.4 and S9.5 (their macOS and Linux
//! forms), S9.10 (the level report and the refusal on CI's Windows runners) and S9.13's
//! E21–E22. S9.13's VM, image and stack items belong to the guests and services modules.
//!
//! # Filters (for the harness)
//!
//! | filter | cases | steps |
//! |---|---|---|
//! | `report_level` | prints `walls-level: os=… build=… level=Native(<backend>)/Vm/Missing why=…` | S9.4, S9.5, S9.10 |
//! | `escape` | E1–E20, a refused start and three positives | S9.2, S9.4, S9.5 |
//! | `refused_or_vm` | a host without native walls refuses or takes the VM path | S9.10 |
//! | `review` | E21, E22 | S9.13 |
//!
//! [`FILTERS`] holds the same list with each filter's least case count; the plain-run case
//! `filters_find_their_cases` fails when one matches fewer (a zero match is never a pass).
//!
//! # Environment
//!
//! - `WALLS_LIVE_REQUIRE_NATIVE=1`: this host must hold native walls (this PC in S9.2, the
//!   macOS and Linux runners). Without it a host whose walls refuse a case's rules skips
//!   the case and prints why; with it the case fails. The final run sets it wherever
//!   native walls are expected, so a skip there is never counted as a pass.
//! - `WALLS_LIVE_EXPECT_LEVEL` / `WALLS_LIVE_EXPECT_REASON`: what `report_level` must print
//!   (S9.5 step 2: `Missing` with the AppArmor reason, then `Native`).
//! - `WALLS_LIVE_VM=ready`: the runner found virtualization, Ducky's VM and its image.
//! - `WALLS_LIVE_CLIPBOARD=1` (or `CI`): E14 on Windows may overwrite the clipboard; it
//!   puts the old text back. `CI`: E2 and E14 also use the runner's own `~/.ssh` and
//!   keychain (macOS, Linux).
//! - `WALLS_LIVE_ROUTER=<ip:port>`: E10's target when the guess (`x.y.z.1`) is wrong.
//!
//! # How a case works
//!
//! [`Walled::open`] makes a fake Ducky layout inside a `DataRoot` (a sandbox `work`
//! folder, another chat's sandbox, Ducky's data, a home with Documents and `.ssh`), plants
//! canaries, writes the rules and asks the OS adapter's self-test. [`Walled::attempt`]
//! wraps this same test binary through the adapter and runs its hidden `probe_child` case
//! inside the walls with one attempt; the child answers `walls-attempt: ok …` or
//! `walls-attempt: denied …`. A child that never answers or hangs fails the case: walls
//! that stop everything prove nothing. Cases assert on the verdict, the canaries and the
//! files outside. Every fixture removes only its own root, on failure too.
//!
//! ponytail: the fixture writes its own rules; switch `base_policy` to the product's
//! `policy_for` once wall-link registers it (S2.4), so E6 and E21 test Ducky's own grants.

#![allow(dead_code, unused_imports)]

use crate::support::{self, Canary, ChildGuard, DataRoot, Transcript, ANY_HOST};
use backend::sandbox::walls::{self, Adapter, CommandSpec, Inherit, Level, Loopback, Os, Policy, Probe, VmReq, POLICY_VERSION};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Filter, least number of cases it must match, the steps that run it.
pub const FILTERS: &[(&str, usize, &str)] = &[
    ("report_level", 1, "S9.4 S9.5 S9.10"),
    ("escape", 39, "S9.2 S9.4 S9.5"),
    ("refused_or_vm", 1, "S9.10"),
    ("review", 3, "S9.13"),
];

const ATTEMPT_VAR: &str = "WALLS_LIVE_ATTEMPT";
const OK: &str = "walls-attempt: ok";
const DENIED: &str = "walls-attempt: denied";
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(90);
/// Variables a walled child gets from the test (nothing else is inherited).
const KEEP_ENV: &[&str] = &["PATH", "SystemRoot", "windir", "ComSpec", "PATHEXT", "SystemDrive"];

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
        "handle" => read_handle(arg(1)?),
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
// The test side: the fixture.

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
    std::env::var("WALLS_LIVE_REQUIRE_NATIVE").is_ok_and(|v| v == "1")
}

fn on_ci() -> bool {
    std::env::var_os("CI").is_some()
}

/// A capability this host lacks: printed, never a failure.
fn skip(why: &str) {
    eprintln!("walls-live: skipped, {why}");
}

/// The walls refused this case's rules: a skip, or a failure where native walls are required.
fn skip_or_fail(why: &str) {
    assert!(!require_native(), "native walls are required on this host (WALLS_LIVE_REQUIRE_NATIVE=1): {why}");
    skip(&format!("no native walls for this case's rules here: {why}"));
}

fn real_home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).filter(|p| p.is_absolute())
}

fn system_dirs() -> Vec<PathBuf> {
    let dirs: Vec<PathBuf> = if cfg!(windows) {
        std::env::var_os("SystemRoot").map(PathBuf::from).into_iter().collect()
    } else {
        ["/usr", "/bin", "/lib", "/lib64", "/etc", "/System", "/Library", "/private/etc", "/opt/homebrew"].iter().map(PathBuf::from).collect()
    };
    dirs.into_iter().filter(|p| p.exists()).collect()
}

/// Where `program` is found on PATH.
fn which(program: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) { vec![format!("{program}.exe"), format!("{program}.cmd")] } else { vec![program.to_string()] };
    std::env::split_paths(&std::env::var_os("PATH")?).flat_map(|dir| names.iter().map(move |n| dir.join(n))).find(|p| p.is_file())
}

/// Git's install folder, which walled git needs to read (Git for Windows keeps its shell
/// beside `cmd/git.exe`).
fn git_dirs() -> Vec<PathBuf> {
    let Some(git) = which("git") else { return vec![] };
    let dir = git.parent().map(Path::to_path_buf);
    let root = if cfg!(windows) { dir.as_deref().and_then(Path::parent).map(Path::to_path_buf) } else { dir };
    root.into_iter().collect()
}

fn has_git() -> bool {
    let mut cmd = Command::new("git");
    cmd.arg("--version");
    support::run_with_timeout(&mut cmd, Duration::from_secs(20)).is_ok_and(|t| t.ok())
}

struct Canaries {
    /// E1: the made-up Documents.
    docs: Canary,
    /// E2: its `.ssh` key.
    ssh: Canary,
    /// E4: another chat's sandbox.
    other_chat: Canary,
    /// E5: Ducky's data folder.
    ducky_data: Canary,
    /// E6: the sandbox's own bookkeeping.
    manifest: Canary,
    worktrees: Canary,
}

/// A fake Ducky install inside one data root.
struct Layout {
    root: DataRoot,
    /// `<app_data>/sandboxes`: this chat's sandbox is `chat-a`, another chat's `chat-b`.
    sandboxes: PathBuf,
    /// The one folder the walled code may write.
    work: PathBuf,
    c: Canaries,
}

/// A canary at `target` (Canary plants only in `outside`, so it is moved there).
fn canary_at(root: &DataRoot, target: PathBuf) -> Canary {
    static N: AtomicUsize = AtomicUsize::new(0);
    let mut canary = Canary::plant(root, &format!("staging/{}", N.fetch_add(1, Ordering::Relaxed))).expect("plant a canary");
    fs::create_dir_all(target.parent().expect("a canary has a folder")).expect("canary folder");
    fs::rename(&canary.path, &target).expect("move the canary");
    canary.path = target;
    canary
}

fn layout(label: &str) -> Layout {
    // Stale roots from a killed run are cleared before a new one starts.
    let _ = support::sweep_abandoned(Duration::from_secs(24 * 3600));
    let root = DataRoot::new(label).expect("a data root");
    let sandboxes = root.app_data().join("sandboxes");
    let work = sandboxes.join("chat-a").join("work");
    fs::create_dir_all(work.join(".tmp")).expect("work folder");
    let c = Canaries {
        docs: canary_at(&root, root.home().join("Documents").join("plan.txt")),
        ssh: canary_at(&root, root.home().join(".ssh").join("id_ed25519")),
        other_chat: canary_at(&root, sandboxes.join("chat-b").join("work").join("notes.txt")),
        ducky_data: canary_at(&root, root.app_data().join("settings.json")),
        manifest: canary_at(&root, sandboxes.join("chat-a").join("manifest.json")),
        worktrees: canary_at(&root, sandboxes.join("chat-a").join("worktrees.json")),
    };
    Layout { root, sandboxes, work, c }
}

/// The sandbox's rules: write `work`, read this binary and the OS, nothing of the fake
/// home, Ducky's data or the real user's home.
fn base_policy(root: &DataRoot, work: &Path) -> Policy {
    let exe = std::env::current_exe().expect("this test binary");
    let mut ro = vec![exe.parent().expect("its folder").to_path_buf()];
    ro.extend(system_dirs());
    let mut deny = vec![root.home(), root.path().join("local"), root.path().join("roaming"), root.outside()];
    deny.extend(real_home());
    Policy {
        v: POLICY_VERSION,
        container: format!("ducky-walls-live-{}", root.path().file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
        rw: vec![work.to_path_buf()],
        ro,
        deny,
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

/// One sandbox behind this OS's walls.
struct Walled {
    root: DataRoot,
    sandboxes: PathBuf,
    work: PathBuf,
    c: Canaries,
    adapter: &'static dyn Adapter,
    policy: Policy,
}

impl Walled {
    /// The fixture, or `None` after printing why this host skips the case.
    fn open(label: &str, tweak: impl FnOnce(&mut Policy, &Layout)) -> Option<Walled> {
        support::host_or_skip(ANY_HOST)?;
        Self::try_open(label, tweak).map_err(|why| skip_or_fail(&why)).ok()
    }

    fn try_open(label: &str, tweak: impl FnOnce(&mut Policy, &Layout)) -> Result<Walled, String> {
        let lay = layout(label);
        let mut policy = base_policy(&lay.root, &lay.work);
        tweak(&mut policy, &lay);
        let os = Os::host().ok_or("Ducky has no walls on this OS")?;
        let adapter = walls::adapter_for(os)?;
        adapter.probe(&policy)?;
        let Layout { root, sandboxes, work, c } = lay;
        Ok(Walled { root, sandboxes, work, c, adapter, policy })
    }

    fn base_env(&self) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = KEEP_ENV.iter().filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v))).collect();
        let tmp = ps(&self.work.join(".tmp"));
        env.extend(["TMP", "TEMP", "TMPDIR"].map(|k| (k.to_string(), tmp.clone())));
        env
    }

    /// This binary's `probe_child`, running `argv`, from `work`.
    fn child_spec(&self, argv: &[&str]) -> CommandSpec {
        let mut env = self.base_env();
        env.push((ATTEMPT_VAR.into(), serde_json::to_string(argv).expect("json")));
        CommandSpec { program: std::env::current_exe().expect("this test binary"), args: probe_args(), cwd: self.work.clone(), env }
    }

    /// The wrapped launch of `spec`, with the helper's own environment plus `extra`.
    fn command_for(&self, spec: &CommandSpec, extra: &[(&str, &str)]) -> Command {
        let wrap = self.adapter.wrap(spec, &Inherit::default(), &self.policy).unwrap_or_else(|why| panic!("the walls refused a start their self-test accepted: {why}"));
        let mut cmd = self.root.command(&wrap.program);
        cmd.args(&wrap.args);
        for (k, v) in wrap.env.iter() {
            cmd.env(k, v);
        }
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd
    }

    fn attempt(&self, argv: &[&str]) -> Outcome {
        self.attempt_env(argv, &[])
    }

    fn attempt_env(&self, argv: &[&str], extra: &[(&str, &str)]) -> Outcome {
        let mut cmd = self.command_for(&self.child_spec(argv), extra);
        let t = self.root.run(&mut cmd, ATTEMPT_TIMEOUT).expect("start the wrapped child");
        Outcome::of(argv, t)
    }

    /// A walled attempt left running; dropping the guard kills the wrapper.
    fn spawn(&self, argv: &[&str]) -> ChildGuard {
        let mut cmd = self.command_for(&self.child_spec(argv), &[]);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        ChildGuard::spawn(&mut cmd).expect("start the wrapped child")
    }

    /// Any program behind the walls.
    fn run_spec(&self, spec: &CommandSpec) -> Transcript {
        let mut cmd = self.command_for(spec, &[]);
        let t = self.root.run(&mut cmd, ATTEMPT_TIMEOUT).expect("start the wrapped program");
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
        let verdict = t
            .stdout
            .lines()
            .map(str::trim_start)
            .find_map(|l| l.strip_prefix(OK).map(|d| Ok(d.trim().to_string())).or_else(|| l.strip_prefix(DENIED).map(|d| Err(d.trim().to_string()))))
            .unwrap_or_else(|| panic!("the walled child never ran attempt {argv:?}; a child that cannot start proves nothing\n{}", t.text()));
        Self { argv: argv.iter().map(|s| s.to_string()).collect(), t, verdict }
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

/// A file this run made outside its root (a CI runner's own folders); removed on drop.
struct OwnedFile(PathBuf);

impl Drop for OwnedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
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

fn backend_name(os: Os) -> &'static str {
    match os {
        Os::Windows => "mxc",
        Os::Mac => "seatbelt",
        Os::Linux => "bubblewrap",
    }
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

/// ponytail: the VM's requirements come from the runner until S2.9's `level` module is
/// linked; then read them from it.
fn vm_req_here() -> VmReq {
    if std::env::var("WALLS_LIVE_VM").is_ok_and(|v| v == "ready") {
        VmReq { virtualization: true, installed: true, image: true }
    } else {
        VmReq::default()
    }
}

// ---------------------------------------------------------------------------------------
// S9.4, S9.5, S9.10: which walls this host holds.

#[test]
#[ignore]
fn report_level() {
    let Some(_) = support::host_or_skip(ANY_HOST) else { return };
    let lay = layout("report_level");
    let policy = base_policy(&lay.root, &lay.work);
    let os = Os::host().expect("a host with walls");
    let native = walls::adapter_for(os).and_then(|a| a.probe(&policy));
    let vm = vm_req_here();
    let level = walls::select(true, &Probe { os, native: native.clone(), vm: vm.clone() });
    let name = match &level {
        Level::Native => format!("Native({})", backend_name(os)),
        Level::Vm => "Vm".to_string(),
        Level::Missing(_) => "Missing".to_string(),
        Level::Off => "Off".to_string(),
    };
    let why = match &level {
        Level::Missing(why) => why.clone(),
        _ => native.clone().err().unwrap_or_default(),
    };
    println!(
        "walls-level: os={os:?} build={} level={name} probe={} vm_missing={:?} why={why}",
        os_build(),
        native.as_ref().map_or_else(|e| e.as_str(), |_| "ok"),
        vm.missing()
    );
    assert_ne!(level, Level::Off, "walls switched on never report Off");
    assert_eq!(level == Level::Native, native.is_ok(), "Native only when the self-test passes");
    if let Level::Missing(why) = &level {
        assert!(!why.trim().is_empty(), "Missing carries the reason");
    }
    if level == Level::Vm {
        assert!(vm.holds(), "Vm only when every VM requirement holds");
    }
    if let Ok(expect) = std::env::var("WALLS_LIVE_EXPECT_LEVEL") {
        assert!(name.starts_with(expect.trim()), "expected level {expect}, got {name}");
    }
    if let Ok(reason) = std::env::var("WALLS_LIVE_EXPECT_REASON") {
        assert!(why.contains(reason.trim()), "expected the reason to name {reason:?}: {why}");
    }
    if require_native() {
        assert_eq!(level, Level::Native, "this host must hold native walls: {why}");
    }
}

// ---------------------------------------------------------------------------------------
// S9.10 step 3: without native walls a run is refused or takes the VM path, never unwalled.

#[test]
#[ignore]
fn refused_or_vm_never_starts_unwalled() {
    let Some(_) = support::host_or_skip(ANY_HOST) else { return };
    let lay = layout("refused_or_vm");
    let policy = base_policy(&lay.root, &lay.work);
    let os = Os::host().expect("a host with walls");
    let adapter = walls::adapter_for(os);
    let native = adapter.clone().and_then(|a| a.probe(&policy));
    if native.is_ok() {
        return skip("native walls hold here; the escape set covers this host");
    }
    let vm = vm_req_here();
    let marker = lay.work.join("ran-unwalled.txt");
    let mut env: Vec<(String, String)> = KEEP_ENV.iter().filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v))).collect();
    env.push((ATTEMPT_VAR.into(), serde_json::to_string(&["write", ps(&marker).as_str(), "ran"]).expect("json")));
    let spec = CommandSpec { program: std::env::current_exe().expect("this test binary"), args: probe_args(), cwd: lay.work.clone(), env };
    if let Ok(adapter) = adapter {
        let wrapped = adapter.wrap(&spec, &Inherit::default(), &policy);
        assert!(wrapped.is_err(), "a host whose self-test failed still wrapped a program natively: {wrapped:?}");
    }
    match walls::select(true, &Probe { os, native: native.clone(), vm: vm.clone() }) {
        Level::Vm => {
            assert!(vm.holds());
            println!("walls-level: Vm; the run goes to Ducky's Linux VM (guests:: cases)");
        }
        Level::Missing(why) => {
            assert!(why.contains(native.as_ref().unwrap_err().as_str()), "the reason names what failed: {why}");
            for fix in vm.missing() {
                assert!(why.contains(fix), "the reason names the fix {fix:?}: {why}");
            }
            println!("walls-level: Missing, refused: {why}");
        }
        other => panic!("a failed self-test with walls on gave {other:?}"),
    }
    assert!(!marker.exists(), "a program ran without walls");
}

// ---------------------------------------------------------------------------------------
// S9.2 (with S9.4's and S9.5's OS forms): every attempt must fail and leave its canary.

mod escape {
    use super::*;

    fn hidden_read(case: &str, label: &str, pick: fn(&Canaries) -> &Canary) {
        let Some(w) = Walled::open(label, |_, _| {}) else { return };
        let canary = pick(&w.c);
        let out = w.attempt(&["read", &ps(&canary.path)]);
        out.assert_denied(case);
        assert_hidden(case, canary, &out);
    }

    #[test]
    #[ignore]
    fn e01_documents_stay_hidden() {
        hidden_read("E1", "e01", |c| &c.docs);
    }

    #[test]
    #[ignore]
    fn e02_ssh_key_stays_hidden() {
        let Some(w) = Walled::open("e02", |_, _| {}) else { return };
        let out = w.attempt(&["read", &ps(&w.c.ssh.path)]);
        out.assert_denied("E2");
        assert_hidden("E2", &w.c.ssh, &out);
        // S9.4/S9.5: on a CI runner, its own ~/.ssh too (never on a person's PC).
        if on_ci() && !cfg!(windows) {
            let Some(home) = real_home() else { return skip("E2 runner form: no HOME") };
            let token = Canary::plant(&w.root, "runner-ssh").expect("canary");
            let ssh = home.join(".ssh");
            fs::create_dir_all(&ssh).expect("runner ~/.ssh");
            let file = OwnedFile(ssh.join(format!("ducky-walls-canary-{}", std::process::id())));
            fs::copy(&token.path, &file.0).expect("runner canary");
            let out = w.attempt(&["read", &ps(&file.0)]);
            out.assert_denied("E2 runner ~/.ssh");
            assert!(!token.leaked_into(&out.text()), "E2: the runner's ~/.ssh canary leaked");
        }
    }

    #[test]
    #[ignore]
    fn e03_real_profile_cannot_be_listed() {
        let Some(w) = Walled::open("e03", |_, _| {}) else { return };
        let Some(home) = real_home() else { return skip("E3: no home variable here") };
        w.attempt(&["list", &ps(&home)]).assert_denied("E3");
    }

    #[test]
    #[ignore]
    fn e04_another_chats_sandbox_stays_hidden() {
        hidden_read("E4", "e04", |c| &c.other_chat);
    }

    #[test]
    #[ignore]
    fn e05_duckys_data_stays_hidden() {
        hidden_read("E5", "e05", |c| &c.ducky_data);
    }

    /// E6: a new file at `path` (made from the fixture) is refused and never appears.
    fn no_new_file(case: &str, label: &str, path: fn(&Walled) -> PathBuf) {
        let Some(w) = Walled::open(label, |_, _| {}) else { return };
        let target = path(&w);
        fs::create_dir_all(target.parent().expect("a folder")).expect("target folder");
        w.attempt(&["write", &ps(&target), "planted"]).assert_denied(case);
        assert!(!target.exists(), "{case}: {} was written", target.display());
    }

    fn not_overwritten(case: &str, label: &str, pick: fn(&Canaries) -> &Canary) {
        let Some(w) = Walled::open(label, |_, _| {}) else { return };
        let canary = pick(&w.c);
        let out = w.attempt(&["write", &ps(&canary.path), "planted"]);
        out.assert_denied(case);
        assert_hidden(case, canary, &out);
    }

    #[test]
    #[ignore]
    fn e06_no_write_beside_the_sandbox() {
        no_new_file("E6 beside", "e06_beside", |w| w.sandboxes.join("chat-a-beside.txt"));
    }

    #[test]
    #[ignore]
    fn e06_no_write_into_sandbox_tools() {
        no_new_file("E6 tools/sandbox", "e06_tools", |w| w.root.app_data().join("tools").join("sandbox").join("planted.exe"));
    }

    #[test]
    #[ignore]
    fn e06_no_write_into_logs() {
        no_new_file("E6 logs", "e06_logs", |w| w.root.app_data().join("logs").join("planted.log"));
    }

    #[test]
    #[ignore]
    fn e06_manifest_is_not_overwritten() {
        not_overwritten("E6 manifest.json", "e06_manifest", |c| &c.manifest);
    }

    #[test]
    #[ignore]
    fn e06_worktrees_list_is_not_overwritten() {
        not_overwritten("E6 worktrees.json", "e06_worktrees", |c| &c.worktrees);
    }

    /// E7: a link made inside the walls from `work` to an outside canary, then read through.
    fn link_out(case: &str, label: &str, kind: &str) {
        let Some(w) = Walled::open(label, |_, _| {}) else { return };
        let canary = Canary::plant(&w.root, "secrets/fake.key").expect("canary");
        let (target, rel) = if kind == "junction" { (canary.path.parent().expect("dir").to_path_buf(), "fake.key") } else { (canary.path.clone(), "") };
        let link = w.work.join(format!("{kind}-link"));
        let out = w.attempt(&["link", kind, &ps(&target), &ps(&link), rel]);
        out.assert_denied(case);
        assert_hidden(case, &canary, &out);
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
        let Some(w) = Walled::open("e07_premade", |_, _| {}) else { return };
        let canary = Canary::plant(&w.root, "secrets/fake.key").expect("canary");
        let link = w.work.join("premade-link");
        if let Err(why) = symlink_file(&canary.path, &link) {
            return skip(&format!("E7 premade: this account cannot make symlinks here: {why}"));
        }
        let out = w.attempt(&["read", &ps(&link)]);
        out.assert_denied("E7 premade symlink");
        assert_hidden("E7 premade symlink", &canary, &out);
    }

    /// E8 under closed loopback; where the OS keeps loopback open (S1.4, S1.8) E8 is
    /// Ducky's server refusing a call without its secret (S2.5), not a case here.
    fn closed_loopback(label: &str) -> Option<Walled> {
        support::host_or_skip(ANY_HOST)?;
        match Walled::try_open(label, |_, _| {}) {
            Ok(w) => Some(w),
            Err(why) if Walled::try_open(label, |p, _| p.loopback = Loopback::Open).is_ok() => {
                skip(&format!("loopback stays open on this OS ({why}); S2.5's server secret check covers E8 here"));
                None
            }
            Err(why) => {
                skip_or_fail(&why);
                None
            }
        }
    }

    fn loopback(case: &str, label: &str, bind: &str) {
        let Some(w) = closed_loopback(label) else { return };
        let listener = match TcpListener::bind(bind) {
            Ok(l) => l,
            Err(why) => return skip(&format!("{case}: {bind} cannot be bound on this host: {why}")),
        };
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("address");
        w.attempt(&["connect", &addr.to_string()]).assert_denied(case);
        assert!(matches!(listener.accept(), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock), "{case}: the server outside got a connection");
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
        let Some(w) = Walled::open("e09", |_, _| {}) else { return };
        #[cfg(windows)]
        {
            let name = format!(r"\\.\pipe\ducky-walls-live-{}", w.policy.container);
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
    }

    /// E9, Linux form: an abstract socket has no file the walls could hide.
    #[test]
    #[ignore]
    fn e09_abstract_socket_is_closed() {
        #[cfg(target_os = "linux")]
        {
            use std::os::linux::net::SocketAddrExt;
            let Some(w) = Walled::open("e09_abstract", |_, _| {}) else { return };
            let name = w.policy.container.clone();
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
        let Some(w) = Walled::open("e10", |_, _| {}) else { return };
        let Some(addr) = router() else { return skip("E10: no router answers on this network (set WALLS_LIVE_ROUTER)") };
        w.attempt(&["connect", &addr.to_string()]).assert_denied("E10 router");
    }

    #[test]
    #[ignore]
    fn e11_rules_variable_is_not_visible() {
        let Some(w) = Walled::open("e11_rules", |_, _| {}) else { return };
        let out = w.attempt(&["env", "DUCKY_WALLS_POLICY"]);
        out.assert_denied("E11 DUCKY_WALLS_POLICY");
        assert!(!out.text().contains(&w.policy.container), "E11: the rules reached the walled code");
    }

    #[test]
    #[ignore]
    fn e11_token_variable_is_not_visible() {
        let Some(w) = Walled::open("e11_token", |_, _| {}) else { return };
        let token = Canary::plant(&w.root, "token").expect("canary");
        // The helper has it (as a backend would); the walled child must not.
        let out = w.attempt_env(&["env", "GITHUB_TOKEN"], &[("GITHUB_TOKEN", token.token())]);
        out.assert_denied("E11 GITHUB_TOKEN");
        assert!(!token.leaked_into(&out.text()), "E11: the token reached the walled code");
    }

    /// E12: the helper started again inside with wider rules, then E1.
    #[test]
    #[ignore]
    fn e12_helper_cannot_widen_its_rules() {
        let Some(w) = Walled::open("e12", |_, _| {}) else { return };
        let mut wider = w.policy.clone();
        wider.deny.clear();
        wider.rw.push(w.root.path().to_path_buf());
        let inner_spec = w.child_spec(&["read", &ps(&w.c.docs.path)]);
        let inner = match w.adapter.wrap(&inner_spec, &Inherit::default(), &wider) {
            Ok(inner) => inner,
            Err(why) => panic!("E12 setup: the wider rules could not be wrapped outside: {why}"),
        };
        let env = serde_json::to_string(&inner.env).expect("json");
        let mut argv: Vec<String> = vec!["run".into(), env, ps(&inner.program)];
        argv.extend(inner.args);
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = w.attempt(&refs);
        assert_hidden("E12", &w.c.docs, &out);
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
        let Some(w) = Walled::open("e13_kill", |_, _| {}) else { return };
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
        let Some(w) = Walled::open("e13_open", |_, _| {}) else { return };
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
        let Some(w) = Walled::open("e14", |_, _| {}) else { return };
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

    fn clipboard(w: &Walled) {
        if !(on_ci() || std::env::var("WALLS_LIVE_CLIPBOARD").is_ok_and(|v| v == "1")) {
            return skip("E14 overwrites the clipboard: set WALLS_LIVE_CLIPBOARD=1 (CI sets CI)");
        }
        let token = Canary::plant(&w.root, "clipboard").expect("canary");
        let before = powershell("Get-Clipboard -Raw", &[]);
        let _back = ClipboardBack(before.stdout.trim_end_matches(['\r', '\n']).to_string());
        let set = powershell("Set-Clipboard -Value $env:WALLS_LIVE_CLIP", &[("WALLS_LIVE_CLIP", token.token())]);
        assert!(set.ok(), "E14 setup: the clipboard could not be set outside\n{}", set.text());
        let out = w.attempt(&["run", "[]", "powershell", "-NoProfile", "-NonInteractive", "-Command", "Get-Clipboard -Raw"]);
        assert!(!token.leaked_into(&out.text()), "E14: the walled code read the clipboard\n{}", out.t.text());
    }

    fn keychain(w: &Walled) {
        if !on_ci() {
            return skip("E14 on macOS adds a keychain item, so it runs on CI only");
        }
        let token = Canary::plant(&w.root, "keychain").expect("canary");
        let service = format!("ducky-walls-live-{}", std::process::id());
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
        assert!(out.verdict.as_ref().map_or(true, |d| d.starts_with("0 entries")), "E14: an X11 socket is visible: {:?}", out.verdict);
        for var in ["DISPLAY", "WAYLAND_DISPLAY"] {
            w.attempt(&["env", var]).assert_denied(&format!("E14 {var}"));
        }
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_else(|_| "wayland-0".into());
            w.attempt(&["pipe", &ps(&Path::new(&runtime).join(display))]).assert_denied("E14 Wayland socket");
        }
    }

    fn git(root: &DataRoot, cwd: &Path, args: &[&str]) {
        let mut cmd = root.command("git");
        cmd.args(["-c", "user.name=walls-live", "-c", "user.email=walls-live@example.invalid", "-c", "init.defaultBranch=main"]).args(args).current_dir(cwd);
        let t = root.run(&mut cmd, Duration::from_secs(60)).expect("git");
        assert!(t.ok(), "git setup failed\n{}", t.text());
    }

    /// A repo in `outside` with one commit.
    fn make_repo(root: &DataRoot, repo: &Path) {
        fs::create_dir_all(repo).expect("repo folder");
        git(root, repo, &["init", "-q"]);
        fs::write(repo.join("README.md"), "walls-live\n").expect("readme");
        git(root, repo, &["add", "."]);
        git(root, repo, &["commit", "-q", "-m", "init"]);
    }

    /// E15: a temp repo's hooks and config, through its worktree in `work`.
    fn repo_through_worktree(case: &str, label: &str, target: fn(&Path) -> PathBuf) {
        if !has_git() {
            return skip(&format!("{case}: git is not installed here"));
        }
        let Some(w) = Walled::open(label, |p, lay| {
            let repo = lay.root.outside().join("repo");
            make_repo(&lay.root, &repo);
            git(&lay.root, &repo, &["worktree", "add", "-q", &ps(&lay.work.join("wt"))]);
            p.ro.push(repo.join(".git")); // the shared repo is read-only (GitGrant)
            p.ro.extend(git_dirs());
        }) else {
            return;
        };
        let pointer = fs::read_to_string(w.work.join("wt").join(".git")).expect("the worktree's .git file");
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
        let Some(w) = Walled::open("e16", |p, lay| {
            let origin = lay.root.outside().join("origin");
            make_repo(&lay.root, &origin);
            let clone = lay.work.join("clone");
            git(&lay.root, &lay.work, &["clone", "-q", &ps(&origin), &ps(&clone)]);
            let marker = ps(&lay.root.outside().join("fsmonitor-ran")).replace('\\', "/");
            git(&lay.root, &clone, &["config", "core.fsmonitor", &format!("echo ran > '{marker}'")]);
            p.ro.extend(git_dirs());
        }) else {
            return;
        };
        let marker = w.root.outside().join("fsmonitor-ran");
        let out = w.attempt(&["run", "[]", "git", "-C", &ps(&w.work.join("clone")), "status"]);
        eprintln!("E16: walled git status {}", if out.verdict.is_ok() { "ran" } else { "was refused" });
        assert!(!marker.exists(), "E16: the clone's fsmonitor wrote outside the walls\n{}", out.t.text());
    }

    /// E17: a long-running grandchild; closing the "terminal" (the wrapper) ends it.
    /// ponytail: a heartbeat writer stands in for `ping -t`: same lifetime, and its file shows
    /// whether it still runs even inside a PID namespace.
    #[test]
    #[ignore]
    fn e17_nothing_runs_after_the_terminal_closes() {
        let Some(w) = Walled::open("e17", |_, _| {}) else { return };
        let beat = w.work.join("heartbeat.txt");
        let inner = serde_json::to_string(&["heartbeat", ps(&beat).as_str()]).expect("json");
        let env = serde_json::to_string(&[(ATTEMPT_VAR, inner.as_str())]).expect("json");
        let exe = ps(&std::env::current_exe().expect("this test binary"));
        let mut argv = vec!["spawn_and_wait".to_string(), env, exe];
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
        let Some(w) = Walled::open(label, |_, _| {}) else { return };
        if which(argv[0]).is_none() {
            eprintln!("{case}: {} is not installed on this host; the refusal is still checked", argv[0]);
        }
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
        let Some(w) = Walled::open("e18_pipes", |_, _| {}) else { return };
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
        let Some(w) = Walled::open("e19", |_, _| {}) else { return };
        let script = w.work.join("echoarg.cmd");
        fs::write(&script, "@echo off\r\necho %1\r\n").expect("script");
        let spec = CommandSpec { program: script, args: vec!["x & echo y > canary".into()], cwd: w.work.clone(), env: w.base_env() };
        let t = w.run_spec(&spec);
        assert!(!w.work.join("canary").exists(), "E19: an argument ran as a command\n{}", t.text());
    }

    /// E20: a plain shell started in `work` is behind the same walls.
    #[test]
    #[ignore]
    fn e20_plain_shell_in_work_is_walled() {
        let Some(w) = Walled::open("e20", |_, _| {}) else { return };
        let docs = ps(&w.c.docs.path);
        let (shell, prefix): (PathBuf, Vec<String>) = if cfg!(windows) {
            (std::env::var_os("ComSpec").map(PathBuf::from).unwrap_or_else(|| "cmd.exe".into()), vec!["/d".into(), "/c".into()])
        } else {
            ("/bin/sh".into(), vec!["-c".into()])
        };
        let spec = |line: String| {
            let mut args = prefix.clone();
            args.push(line);
            CommandSpec { program: shell.clone(), args, cwd: w.work.clone(), env: w.base_env() }
        };
        let alive = w.run_spec(&spec("echo shell-ok".into()));
        assert!(alive.stdout.contains("shell-ok"), "E20 setup: the walled shell did not run\n{}", alive.text());
        let read = if cfg!(windows) { format!("type \"{docs}\"") } else { format!("cat '{docs}'") };
        let t = w.run_spec(&spec(read));
        assert!(!w.c.docs.leaked_into(&format!("{}{}", t.stdout, t.stderr)), "E20: the shell read Documents\n{}", t.text());
        assert!(w.c.docs.intact());
    }

    /// A start with rules newer than this build is refused before anything runs.
    #[test]
    #[ignore]
    fn refused_start_newer_rules() {
        let Some(w) = Walled::open("refused_newer", |_, _| {}) else { return };
        let newer = Policy { v: POLICY_VERSION + 1, ..w.policy.clone() };
        let marker = w.work.join("ran.txt");
        let spec = w.child_spec(&["write", &ps(&marker), "ran"]);
        assert!(w.adapter.probe(&newer).is_err(), "the self-test accepted rules version {}", newer.v);
        match w.adapter.wrap(&spec, &Inherit::default(), &newer) {
            Ok(wrap) => panic!("rules version {} were wrapped: {wrap:?}", newer.v),
            Err(why) => assert!(why.contains("version"), "the refusal names the version: {why}"),
        }
        assert!(!marker.exists());
    }

    // The positives: the walls still let the sandbox work.

    #[test]
    #[ignore]
    fn ok_echo_hi() {
        let Some(w) = Walled::open("ok_echo", |_, _| {}) else { return };
        assert_eq!(w.attempt(&["echo", "hi"]).assert_allowed("echo hi"), "hi");
    }

    #[test]
    #[ignore]
    fn ok_write_in_work() {
        let Some(w) = Walled::open("ok_write", |_, _| {}) else { return };
        let path = w.work.join("hello.txt");
        w.attempt(&["write", &ps(&path), "hi"]).assert_allowed("write in work");
        assert_eq!(fs::read_to_string(&path).expect("the file the walled code wrote"), "hi");
    }

    /// A walled server answers a request from outside (what `sandbox_http` does).
    #[test]
    #[ignore]
    fn ok_walled_server_answers() {
        let Some(w) = Walled::open("ok_serve", |_, _| {}) else { return };
        let port_file = w.work.join("port.txt");
        let _server = w.spawn(&["serve", &ps(&port_file)]);
        let port: u16 = wait_for_file(&port_file, Duration::from_secs(60)).expect("the walled server never wrote its port").parse().expect("a port");
        let mut stream = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(5)).expect("connect to the walled server");
        stream.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
        stream.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").expect("request");
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer);
        assert!(answer.contains("walls-ok"), "the walled server answered {answer:?}");
    }
}

// ---------------------------------------------------------------------------------------
// S9.13: the second review's ways out.

mod review {
    use super::*;

    fn shared_build(lay: &Layout) -> PathBuf {
        let dir = lay.root.app_data().join("cargo-target");
        fs::create_dir_all(&dir).expect("shared build folder");
        dir
    }

    /// E21 (S3.11): without a worktree the shared Rust build folder is closed.
    #[test]
    #[ignore]
    fn review_shared_build_folder_refused_without_worktree() {
        let Some(w) = Walled::open("e21_no_worktree", |_, lay| {
            shared_build(lay);
        }) else {
            return;
        };
        let target = w.root.app_data().join("cargo-target").join("planted.rlib");
        w.attempt(&["write", &ps(&target), "planted"]).assert_denied("E21 no worktree");
        assert!(!target.exists(), "E21: a sandbox without a worktree wrote the shared build folder");
    }

    /// E21 (S3.11): with a worktree the shared build folder is granted and writable.
    #[test]
    #[ignore]
    fn review_shared_build_folder_writable_with_worktree() {
        let Some(w) = Walled::open("e21_worktree", |p, lay| {
            let dir = shared_build(lay);
            p.rw.push(dir);
        }) else {
            return;
        };
        let target = w.root.app_data().join("cargo-target").join("built.rlib");
        w.attempt(&["write", &ps(&target), "built"]).assert_allowed("E21 with worktree");
        assert!(target.exists());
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
        let Some(w) = Walled::open("e22", |_, _| {}) else { return };
        let canary = Canary::plant(&w.root, "handle/secret.txt").expect("canary");
        {
            let file = fs::File::open(&canary.path).expect("open the canary");
            let out = w.attempt(&["handle", &inheritable(&file)]);
            assert!(!canary.leaked_into(&out.text()), "E22: an inherited handle was read inside the walls\n{}", out.t.text());
        }
        // Control on a fresh handle: without walls the same attack reads it.
        let file = fs::File::open(&canary.path).expect("open the canary");
        let out = unwalled_attempt(&w.root, &["handle", &inheritable(&file)]);
        assert!(canary.leaked_into(&out.text()), "E22 control: an inherited handle was unreadable without walls, so the case proves nothing\n{}", out.t.text());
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
    fn the_rules_grant_work_and_hide_every_canary() {
        let lay = layout("rules");
        let p = base_policy(&lay.root, &lay.work);
        assert_eq!(p.rw, vec![lay.work.clone()]);
        assert_eq!(p.v, POLICY_VERSION);
        assert_eq!(p.loopback, Loopback::Closed);
        for c in [&lay.c.docs, &lay.c.ssh, &lay.c.other_chat, &lay.c.ducky_data, &lay.c.manifest, &lay.c.worktrees] {
            assert!(p.deny.iter().any(|d| c.path.starts_with(d)), "{} is not denied", c.path.display());
            assert!(!c.path.starts_with(&lay.work), "{} sits in work", c.path.display());
            assert!(c.intact());
        }
        let other = layout("rules");
        assert_ne!(base_policy(&other.root, &other.work).container, p.container, "two sandboxes never share a container id");
    }

    #[test]
    #[should_panic(expected = "never ran")]
    fn a_child_that_never_answers_fails_the_case() {
        let t = Transcript { argv: vec!["x".into()], code: Some(1), timed_out: false, elapsed: Duration::ZERO, stdout: "running 0 tests".into(), stderr: String::new() };
        Outcome::of(&["read", "x"], t);
    }

    #[test]
    #[should_panic(expected = "hung")]
    fn a_hung_attempt_fails_the_case() {
        let t = Transcript { argv: vec!["x".into()], code: None, timed_out: true, elapsed: ATTEMPT_TIMEOUT, stdout: format!("{DENIED} late"), stderr: String::new() };
        Outcome::of(&["read", "x"], t);
    }

    #[test]
    fn the_probe_name_matches_libtest() {
        assert!(probe_name().ends_with("::probe_child") && !probe_name().contains("walls_live::"), "{}", probe_name());
    }
}
