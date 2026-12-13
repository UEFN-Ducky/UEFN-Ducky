//! S9.11: launch speed with the walls on (filter `speed::`, step S9.11 in `STEPS`).
//!
//! ```text
//! WALLS_LIVE_STEP=S9.11 cargo test -p backend --release --test walls_live -- --ignored --exact launch --nocapture
//! cargo test -p backend --release --test walls_live -- --ignored speed::   # the same cases by hand
//! ```
//!
//! Every case times the product's own code: the rules from `walls::rules_in` and
//! `walls::policy::policy_for`, the level from `walls::level::level()`, the launch from the
//! registered adapter's `wrap`, and the relay's forward from `sandbox::relay`. Budgets are
//! medians of [`TRIALS`] matched trials: control and subject back to back, the order flipping
//! each trial (ABBA), after [`WARMUP`] discarded rounds. A noisy control means a busy host:
//! the case fails as `unmeasured: …` (rerun on an idle PC), never as a budget miss.
//! No walls on this PC (`Level::Missing`), the VM's walls or no VM engine for the relay:
//! skip with the reason. No adapter registered, or a CLI role answering 69: fail.
//! Live cases run one at a time ([`serial`]) so they never time each other.
//!
//! The idle half of S9.11 (no helper, relay or engine at rest; the machine stops within
//! the idle time plus a minute) is `tests/perf/test_process_budgets.py -k sandbox`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use backend::sandbox::relay;
use backend::sandbox::vm::{guest, image};
use backend::sandbox::walls::git::GitPaths;
use backend::sandbox::walls::level::{self, Level as Machine};
use backend::sandbox::walls::{self, Adapter, CommandSpec, Inherit, Os, Policy, WrapSpec};

use super::support::{self, ChildGuard, DataRoot, Transcript, ANY_HOST};

/// The live cases here, for the harness (`speed::` matches all of them).
pub const CASES: &[&str] = &[
    "speed::speed_a_walled_echo_adds_little",
    "speed::speed_the_level_is_decided_once",
    "speed::speed_rules_are_cheap",
    "speed::speed_the_relay_is_not_a_bottleneck",
];

pub const TRIALS: usize = 20;
pub const WARMUP: usize = 2;
/// One command's limit: past it the trial fails instead of hanging the run.
const RUN_TIMEOUT: Duration = Duration::from_secs(30);

// S9.11's budgets.
const ECHO_EXTRA: Duration = Duration::from_millis(150);
const LEVEL_FIRST: Duration = Duration::from_secs(2);
const LEVEL_LATER: Duration = Duration::from_millis(1);
const RULES: Duration = Duration::from_millis(20);
const RELAY_MB_PER_S: f64 = 50.0;
const RELAY_EXTRA: Duration = Duration::from_millis(5);
const RELAY_BULK: usize = 10 * 1024 * 1024;
const RELAY_SMALL: usize = 100;
/// The walled server's port inside the VM box.
const BOX_PORT: u16 = 7000;
/// Labels every box these cases start, so a killed run's box is found and removed.
const BOX_LABEL: &str = "walls-live-speed";

// ── measurement ─────────────────────────────────────────────────────────────────────

/// The middle value (mean of the two middle ones for an even count).
pub fn median(samples: &[Duration]) -> Duration {
    assert!(!samples.is_empty(), "median of no samples");
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2
    }
}

fn percentile(samples: &[Duration], p: usize) -> Duration {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    sorted[(sorted.len() - 1) * p / 100]
}

/// Matched samples: `control[i]` and `subject[i]` ran back to back.
#[derive(Debug, Clone)]
pub struct Paired {
    pub control: Vec<Duration>,
    pub subject: Vec<Duration>,
}

impl Paired {
    /// How much slower the subject's median is than the control's.
    pub fn extra(&self) -> Duration {
        median(&self.subject).saturating_sub(median(&self.control))
    }

    /// `Err(reason)` when the control's own spread says the host was busy: its 10th to
    /// 90th percentile span is wider than its median plus 20 ms.
    pub fn quiet(&self) -> Result<(), String> {
        let (low, mid, high) = (percentile(&self.control, 10), median(&self.control), percentile(&self.control, 90));
        if high - low > mid + Duration::from_millis(20) {
            return Err(format!("host contended: the control spread {low:?}..{high:?} around a median of {mid:?}"));
        }
        Ok(())
    }

    pub fn line(&self) -> String {
        format!("control median {:?}, subject median {:?}, +{:?} over {} trials", median(&self.control), median(&self.subject), self.extra(), self.subject.len())
    }
}

/// `trials` matched pairs after `warmup` discarded ones; a failed run fails the whole set.
pub fn paired(
    trials: usize,
    warmup: usize,
    mut control: impl FnMut() -> Result<Duration, String>,
    mut subject: impl FnMut() -> Result<Duration, String>,
) -> Result<Paired, String> {
    let mut out = Paired { control: Vec::with_capacity(trials), subject: Vec::with_capacity(trials) };
    for i in 0..warmup + trials {
        let (c, s) = if i % 2 == 0 {
            let c = control().map_err(|e| format!("control trial {i}: {e}"))?;
            (c, subject().map_err(|e| format!("walled trial {i}: {e}"))?)
        } else {
            let s = subject().map_err(|e| format!("walled trial {i}: {e}"))?;
            (control().map_err(|e| format!("control trial {i}: {e}"))?, s)
        };
        if i >= warmup {
            out.control.push(c);
            out.subject.push(s);
        }
    }
    Ok(out)
}

/// `trials` timings of `run` after `warmup` discarded ones.
pub fn sampled(trials: usize, warmup: usize, mut run: impl FnMut() -> Result<Duration, String>) -> Result<Vec<Duration>, String> {
    let mut out = Vec::with_capacity(trials);
    for i in 0..warmup + trials {
        let took = run().map_err(|e| format!("trial {i}: {e}"))?;
        if i >= warmup {
            out.push(took);
        }
    }
    Ok(out)
}

/// A run's time, or why it does not count: timed out, failed, or missing `expect`.
pub fn judged(run: &Transcript, expect: &str) -> Result<Duration, String> {
    if run.timed_out {
        return Err(format!("timed out after {:?}\n{}", run.elapsed, run.text()));
    }
    if !run.ok() || !run.stdout.contains(expect) {
        return Err(format!("expected exit 0 and {expect:?} on stdout\n{}", run.text()));
    }
    Ok(run.elapsed)
}

/// A fixed bit of CPU work: the control for in-process timings (it slows when the host is busy).
fn spin() -> Result<Duration, String> {
    let started = Instant::now();
    let mut x = 0u64;
    for i in 0..20_000u64 {
        x = x.wrapping_mul(31).wrapping_add(std::hint::black_box(i));
    }
    std::hint::black_box(x);
    Ok(started.elapsed())
}

fn within(case: &str, what: &str, value: Duration, budget: Duration) {
    eprintln!("speed: {case}: {what} {value:?} (budget {budget:?})");
    assert!(value <= budget, "{case}: {what} {value:?} is over its {budget:?} budget");
}

fn measured_or_fail(case: &str, result: Result<Paired, String>) -> Paired {
    let paired = result.unwrap_or_else(|why| panic!("{case}: {why}"));
    if let Err(why) = paired.quiet() {
        panic!("{case}: unmeasured: {why}; rerun on an idle PC ({})", paired.line());
    }
    eprintln!("speed: {case}: {}", paired.line());
    paired
}

/// One live case at a time in this process: no case times another's work.
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Processes this one started that still run (`ps`, which macOS's table runs to read itself, aside).
fn children_now() -> usize {
    let me = i64::from(std::process::id());
    let table = backend::proc::table();
    backend::proc::tree(&table, me).into_iter().filter(|pid| *pid != me && table[pid].name != "ps").count()
}

/// Runs `work` while another thread keeps counting this process's children; returns
/// `work`'s answer and the most children seen at once.
fn counting_children<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            let (mut peak, mut looks) = (0, 0usize);
            while !stop.load(Ordering::SeqCst) || looks == 0 {
                peak = peak.max(children_now());
                looks += 1;
            }
            (peak, looks)
        });
        let answer = work();
        stop.store(true, Ordering::SeqCst);
        let (peak, looks) = watcher.join().expect("the child counter");
        (answer, peak, looks)
    })
}

// ── this PC's walls ─────────────────────────────────────────────────────────────────

/// This OS's walls, or `None` with the reason printed (no walls on this PC, or the VM's).
/// A build with no adapter registered fails: that is the product missing, not the PC.
fn native_walls(case: &str) -> Option<(Os, &'static dyn Adapter)> {
    support::host_or_skip(ANY_HOST)?;
    let os = Os::host().expect("walls_live runs on Windows, macOS and Linux");
    let adapter = walls::adapter_for(os).unwrap_or_else(|why| panic!("{case}: {why}"));
    match level::level() {
        Machine::Native(held_by) => {
            eprintln!("speed: {case}: native walls ({held_by})");
            Some((os, adapter))
        }
        Machine::Missing(why) => {
            eprintln!("walls-live: skipped, this PC has no sandbox walls: {why}");
            None
        }
        Machine::Vm => {
            eprintln!("walls-live: skipped, this PC's walls are Ducky's Linux VM: the native launch budgets don't apply");
            None
        }
        Machine::Off => panic!("{case}: {}", level::OFF_WHY),
    }
}

/// A sandbox folder in `root` with `worktrees` checked-out worktrees' git grants.
struct Sandbox {
    dir: PathBuf,
    worktrees: Vec<PathBuf>,
    git: GitPaths,
}

fn sandbox(root: &DataRoot, worktrees: usize) -> Sandbox {
    let dir = root.path().join("sandbox");
    let mut out = Sandbox { worktrees: Vec::new(), git: GitPaths::default(), dir: dir.clone() };
    for i in 0..worktrees {
        let (git_dir, tree) = (root.path().join(format!("repo{i}")).join(".git"), dir.join("work").join(format!("tree{i}")));
        for made in [git_dir.join("objects"), git_dir.join("refs"), git_dir.join("worktrees").join(format!("tree{i}")), tree.clone()] {
            std::fs::create_dir_all(&made).expect("worktree folders");
        }
        out.git.rw.extend([git_dir.join("objects"), git_dir.join("refs"), git_dir.join("worktrees").join(format!("tree{i}"))]);
        out.git.ro.push(git_dir);
        out.worktrees.push(tree);
    }
    out
}

/// The product's rules for `sb` on `os` (what `walls::rules` builds for a real sandbox).
fn rules(os: Os, root: &DataRoot, sb: &Sandbox) -> Result<Policy, String> {
    let owner = format!("speed-{}", std::process::id());
    walls::rules_in(os, &sb.dir, &root.home(), &[], &owner, false, sb.git.clone(), None)
}

/// `echo hi` on this OS, run in `cwd`.
fn echo(cwd: &Path) -> CommandSpec {
    let (program, args) = if cfg!(windows) {
        (std::env::var_os("ComSpec").map(PathBuf::from).unwrap_or_else(|| "cmd.exe".into()), vec!["/c", "echo", "hi"])
    } else {
        (PathBuf::from("/bin/echo"), vec!["hi"])
    };
    CommandSpec { program, args: args.into_iter().map(String::from).collect(), cwd: cwd.to_path_buf(), env: vec![] }
}

/// The backend this test binary was built with.
fn backend_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_Ducky-Backend"))
}

/// `wrap`'s launch as a command in `root`. An adapter that names the running program
/// (the walled helper is the backend itself) gets the built backend, not this test.
fn wrapped(root: &DataRoot, wrap: &WrapSpec) -> Command {
    let me = std::env::current_exe().ok();
    let program = if Some(&wrap.program) == me.as_ref() { backend_exe() } else { wrap.program.clone() };
    let mut cmd = root.command(program);
    cmd.args(&wrap.args).envs(wrap.env.iter().map(|(k, v)| (k, v)));
    cmd
}

// ── S9.11 cases ─────────────────────────────────────────────────────────────────────

/// S9.11.1: a walled `echo hi` is at most 150 ms slower than the same command unwalled.
/// If this fails, look for a self-test or probe on each spawn (it belongs in `level()`).
#[test]
#[ignore]
fn speed_a_walled_echo_adds_little() {
    let case = "speed_a_walled_echo_adds_little";
    let _one = serial();
    let Some((os, adapter)) = native_walls(case) else { return };
    let root = DataRoot::new(case).expect("data root");
    let sb = sandbox(&root, 1);
    let policy = rules(os, &root, &sb).unwrap_or_else(|why| panic!("{case}: rules refused: {why}"));
    let spec = echo(&sb.worktrees[0]);
    let wrap = adapter.wrap(&spec, &Inherit::default(), &policy).unwrap_or_else(|why| panic!("{case}: wrap refused: {why}"));
    let paired = measured_or_fail(
        case,
        paired(
            TRIALS,
            WARMUP,
            || {
                let mut cmd = root.command(&spec.program);
                cmd.args(&spec.args).current_dir(&spec.cwd);
                judged(&support::run_with_timeout(&mut cmd, RUN_TIMEOUT).map_err(|e| e.to_string())?, "hi")
            },
            || judged(&support::run_with_timeout(&mut wrapped(&root, &wrap), RUN_TIMEOUT).map_err(|e| e.to_string())?, "hi"),
        ),
    );
    within(case, "walled echo adds", paired.extra(), ECHO_EXTRA);
}

/// S9.11.2: deciding the level takes at most 2 s, cold (a fresh `Ducky-Backend sandbox-check`
/// that must write its report); every later `walls::level::level()` takes under 1 ms.
#[test]
#[ignore]
fn speed_the_level_is_decided_once() {
    let case = "speed_the_level_is_decided_once";
    let _one = serial();
    let started = Instant::now();
    let Some(_) = native_walls(case) else { return }; // the first in-process call (or a cached one)
    within(case, "first level() in this process", started.elapsed(), LEVEL_FIRST);

    let root = DataRoot::new(case).expect("data root");
    let report = root.path().join("check.json");
    let cold = sampled(TRIALS, WARMUP, || {
        let _ = std::fs::remove_file(&report); // stale: each run must write its own
        let mut cmd = root.command(backend_exe());
        cmd.args(["sandbox-check", "--out"]).arg(&report);
        let run = support::run_with_timeout(&mut cmd, RUN_TIMEOUT).map_err(|e| e.to_string())?;
        if run.code == Some(i32::from(backend::cli::EXIT_UNAVAILABLE)) {
            return Err(format!("sandbox-check is not wired in this build\n{}", run.text()));
        }
        if run.timed_out || !run.ok() {
            return Err(format!("sandbox-check failed on a PC whose walls hold\n{}", run.text()));
        }
        if !report.is_file() {
            return Err(format!("sandbox-check wrote no report to {}\n{}", report.display(), run.text()));
        }
        Ok(run.elapsed)
    })
    .unwrap_or_else(|why| panic!("{case}: {why}"));
    within(case, "cold level decision (a fresh process) median", median(&cold), LEVEL_FIRST);

    let later = measured_or_fail(
        case,
        paired(TRIALS, WARMUP, spin, || {
            let started = Instant::now();
            let now = std::hint::black_box(level::level());
            let took = started.elapsed();
            match now {
                Machine::Native(_) => Ok(took),
                other => Err(format!("the level changed mid-run to {other:?}")),
            }
        }),
    );
    within(case, "later level() median", median(&later.subject), LEVEL_LATER);
}

/// S9.11.3: the rules for a sandbox with three worktrees (`walls::rules_in`) and their
/// request (`walls::policy::policy_for`) take under 20 ms and start no process.
#[test]
#[ignore]
fn speed_rules_are_cheap() {
    let case = "speed_rules_are_cheap";
    let _one = serial();
    let Some((os, _)) = native_walls(case) else { return };
    let root = DataRoot::new(case).expect("data root");
    let sb = sandbox(&root, 3);
    let spec = echo(&sb.worktrees[0]);
    let before = children_now();
    let (times, peak, looks) = counting_children(|| {
        sampled(TRIALS, WARMUP, || {
            let started = Instant::now();
            let policy = rules(os, &root, &sb).map_err(|why| format!("rules refused: {why}"))?;
            if !sb.worktrees.iter().all(|tree| policy.rw.iter().any(|rw| tree.starts_with(rw))) {
                return Err(format!("the rules grant not every worktree: rw {:?}", policy.rw));
            }
            walls::policy::policy_for(os, &policy, &spec).map_err(|why| format!("policy_for refused: {why}"))?;
            Ok(started.elapsed())
        })
    });
    let times = times.unwrap_or_else(|why| panic!("{case}: {why}"));
    within(case, "rules and request for three worktrees, median", median(&times), RULES);
    within(case, "slowest of them", *times.iter().max().unwrap(), RULES * 2);
    let after = children_now();
    eprintln!("speed: {case}: children {before} before, at most {peak} during ({looks} looks), {after} after");
    assert!(peak <= before && after <= before, "{case}: building the rules started a process ({before} -> {peak} -> {after})");
}

/// The box these cases start; removed when dropped, also when the case fails.
struct BoxGuard(String);

impl Drop for BoxGuard {
    fn drop(&mut self) {
        let _ = support::run_with_timeout(Command::new("podman").args(["rm", "-f", "-t", "0", &self.0]), Duration::from_secs(60));
    }
}

fn podman(args: &[&str], timeout: Duration) -> Transcript {
    support::run_with_timeout(Command::new("podman").args(args), timeout).unwrap_or_else(|e| Transcript {
        argv: std::iter::once("podman").chain(args.iter().copied()).map(String::from).collect(),
        code: None,
        timed_out: false,
        elapsed: Duration::ZERO,
        stdout: String::new(),
        stderr: e.to_string(),
    })
}

/// Removes boxes a killed run of these cases left behind (only ones with [`BOX_LABEL`]).
fn sweep_boxes() {
    let listed = podman(&["ps", "-a", "--filter", &format!("label={BOX_LABEL}"), "--format", "{{.Names}}"], Duration::from_secs(60));
    for name in listed.stdout.lines().map(str::trim).filter(|n| !n.is_empty()) {
        drop(BoxGuard(name.to_string()));
    }
}

/// One small request straight through the VM's own relay path (`podman exec -i <box> nc`),
/// without Ducky's forward: the control the forward is compared with.
fn small_direct(box_name: &str) -> Result<Duration, String> {
    let started = Instant::now();
    let mut cmd = Command::new("podman");
    cmd.args(["exec", "-i", box_name, "nc", "127.0.0.1", &BOX_PORT.to_string()]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = ChildGuard::spawn(&mut cmd).map_err(|e| format!("podman exec: {e}"))?;
    let (mut stdin, mut stdout) = (child.0.stdin.take().unwrap(), child.0.stdout.take().unwrap());
    let sent = [0xa5u8; 64];
    stdin.write_all(&sent).map_err(|e| e.to_string())?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut back = [0u8; 64];
        let _ = tx.send(stdout.read_exact(&mut back).map(|_| back));
    });
    let back = rx.recv_timeout(RUN_TIMEOUT).map_err(|_| "no echo back in time".to_string())?.map_err(|e| format!("no echo back: {e}"))?;
    if back != sent {
        return Err("the echo came back changed".into());
    }
    Ok(started.elapsed())
}

/// S9.11.4: through the product's forward (`relay::Relays::open` with its `relay::Vm`
/// spawner, what `relay::ensure` opens for a VM sandbox) to a server inside a real VM box:
/// 10 MB at 50 MB/s or more; 100 small requests at most 5 ms each slower than the box's
/// own path without the forward. Windows native walls have no forward (S3.6b): the case
/// prints the product's answer for them and measures the VM forward.
#[test]
#[ignore]
fn speed_the_relay_is_not_a_bottleneck() {
    let case = "speed_the_relay_is_not_a_bottleneck";
    let _one = serial();
    let Some(_) = support::host_or_skip(ANY_HOST) else { return };
    let os = Os::host().expect("walls_live runs on Windows, macOS and Linux");
    walls::adapter_for(os).unwrap_or_else(|why| panic!("{case}: {why}"));
    match level::level() {
        Machine::Missing(why) => return eprintln!("walls-live: skipped, this PC has no sandbox walls: {why}"),
        Machine::Off => panic!("{case}: {}", level::OFF_WHY),
        Machine::Native(_) | Machine::Vm => {}
    }
    let native = relay::way(relay::Walls::Native { loopback_open: false }, cfg!(windows));
    eprintln!("speed: {case}: native walls with a closed loopback: {native:?}");

    let info = podman(&["info", "--format", "{{.Host.Arch}}"], Duration::from_secs(120));
    if !info.ok() {
        return eprintln!("walls-live: skipped, no VM engine runs on this PC (forwards exist only for VM sandboxes)\n{}", info.text());
    }
    let tag = image::box_image();
    if !podman(&["image", "exists", &tag], Duration::from_secs(60)).ok() {
        return eprintln!("walls-live: skipped, the VM box image {tag} is not on this PC: open a VM sandbox once (vm::start_box builds it)");
    }
    sweep_boxes();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let conv = format!("walls-live-speed-{}-{nanos}", std::process::id());
    let name = guest::box_name(&conv);
    let server = format!("while :; do rm -f /tmp/f; mkfifo /tmp/f; cat /tmp/f | nc -l 127.0.0.1 {BOX_PORT} > /tmp/f; done");
    let started = podman(&["run", "-d", "--label", &format!("{BOX_LABEL}=1"), "--name", &name, &tag, "bash", "-c", &server], Duration::from_secs(300));
    let _box = BoxGuard(name.clone());
    assert!(started.ok(), "{case}: the box did not start\n{}", started.text());
    let deadline = Instant::now() + Duration::from_secs(30);
    while !podman(&["exec", &name, "nc", "-z", "127.0.0.1", &BOX_PORT.to_string()], RUN_TIMEOUT).ok() {
        assert!(Instant::now() < deadline, "{case}: the walled server never listened in {name}");
        std::thread::sleep(Duration::from_millis(200));
    }

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let relays = relay::Relays::new(relay::IDLE);
    let spawner: Arc<dyn relay::Spawner> = Arc::new(relay::Vm { conv_id: conv.clone() });
    let local = rt
        .block_on(relays.open(&conv, BOX_PORT, &[i64::from(BOX_PORT)], spawner))
        .unwrap_or_else(|why| panic!("{case}: the relay refused the forward: {why}"));
    let forward: SocketAddr = format!("127.0.0.1:{local}").parse().unwrap();

    let bulk_times = sampled(TRIALS, WARMUP, || bulk(forward)).unwrap_or_else(|why| panic!("{case}: bulk: {why}"));
    let mb_per_s = RELAY_BULK as f64 / (1024.0 * 1024.0) / median(&bulk_times).as_secs_f64();
    eprintln!("speed: {case}: 10 MB through the relay's forward at {mb_per_s:.0} MB/s (budget {RELAY_MB_PER_S:.0})");
    assert!(mb_per_s >= RELAY_MB_PER_S, "{case}: the forward moves {mb_per_s:.0} MB/s, under {RELAY_MB_PER_S:.0} MB/s");

    let smalls = measured_or_fail(case, paired(RELAY_SMALL, WARMUP, || small_direct(&name), || small(forward)));
    within(case, "small request through the forward adds", smalls.extra(), RELAY_EXTRA);
    assert!(relays.count(&conv) == 1, "{case}: the forward closed during the run");
    relays.close(&conv);
}

/// 10 MB to an echo server and back; the time until the last byte returned.
fn bulk(to: SocketAddr) -> Result<Duration, String> {
    let started = Instant::now();
    let mut conn = TcpStream::connect_timeout(&to, RUN_TIMEOUT).map_err(|e| format!("connect {to}: {e}"))?;
    conn.set_read_timeout(Some(RUN_TIMEOUT)).ok();
    let mut writer = conn.try_clone().map_err(|e| e.to_string())?;
    // Never half-close: the relay ends a connection when either way ends.
    let sending = std::thread::spawn(move || {
        let chunk = vec![0x5au8; 64 * 1024];
        (0..RELAY_BULK / chunk.len()).try_for_each(|_| writer.write_all(&chunk))
    });
    let mut back = vec![0u8; RELAY_BULK];
    conn.read_exact(&mut back).map_err(|e| format!("got less than {RELAY_BULK} bytes back: {e}"))?;
    sending.join().map_err(|_| "the sender panicked".to_string())?.map_err(|e| e.to_string())?;
    if back.iter().any(|b| *b != 0x5a) {
        return Err("the bytes came back changed".into());
    }
    Ok(started.elapsed())
}

/// 64 bytes to an echo server on a new connection and back.
fn small(to: SocketAddr) -> Result<Duration, String> {
    let started = Instant::now();
    let mut conn = TcpStream::connect_timeout(&to, RUN_TIMEOUT).map_err(|e| format!("connect {to}: {e}"))?;
    conn.set_read_timeout(Some(RUN_TIMEOUT)).ok();
    let sent = [0xa5u8; 64];
    conn.write_all(&sent).map_err(|e| e.to_string())?;
    let mut back = [0u8; 64];
    conn.read_exact(&mut back).map_err(|e| format!("no echo back: {e}"))?;
    if back != sent {
        return Err("the echo came back changed".into());
    }
    Ok(started.elapsed())
}

// ── the measurement itself (plain `cargo test`) ─────────────────────────────────────

mod math {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// A local echo server: the stand-in for the box's server in the plain checks only.
    fn echo_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("echo listener");
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut conn = conn;
                    let mut out = conn.try_clone().unwrap();
                    let _ = std::io::copy(&mut conn, &mut out);
                });
            }
        });
        addr
    }

    #[test]
    fn medians_of_odd_and_even_counts() {
        assert_eq!(median(&[MS(5), MS(1), MS(3)]), MS(3));
        assert_eq!(median(&[MS(4), MS(1), MS(3), MS(2)]), Duration::from_micros(2500));
    }

    #[test]
    fn twenty_matched_trials_give_a_median_and_warmups_are_dropped() {
        let (mut c, mut s) = (0u64, 0u64);
        let p = paired(TRIALS, WARMUP, || { c += 1; Ok(MS(10 + c)) }, || { s += 1; Ok(MS(40 + s)) }).unwrap();
        assert_eq!((p.control.len(), p.subject.len()), (TRIALS, TRIALS));
        assert_eq!(p.control[0], MS(10 + WARMUP as u64 + 1), "the warmup rounds are not samples");
        assert_eq!(p.extra(), MS(30));
        assert!(p.quiet().is_ok(), "{}", p.line());
    }

    #[test]
    fn pairs_flip_their_order_each_trial() {
        let order = std::cell::RefCell::new(String::new());
        paired(4, 0, || { order.borrow_mut().push('c'); Ok(MS(1)) }, || { order.borrow_mut().push('s'); Ok(MS(1)) }).unwrap();
        assert_eq!(order.into_inner(), "cssccssc", "control first, then walled first, alternating");
    }

    #[test]
    fn a_failed_trial_fails_the_set_and_names_its_side() {
        let err = paired(3, 0, || Ok(MS(1)), || Err("refused".into())).unwrap_err();
        assert!(err.contains("walled trial 0") && err.contains("refused"), "{err}");
        assert!(sampled(3, 1, || Err("boom".into())).unwrap_err().contains("trial 0"));
    }

    #[test]
    fn a_noisy_control_is_unmeasured_not_a_verdict() {
        let mut control: Vec<Duration> = (0..TRIALS).map(|_| MS(10)).collect();
        let quiet = Paired { subject: control.clone(), control: control.clone() };
        assert!(quiet.quiet().is_ok());
        for slow in &mut control[16..] {
            *slow = MS(400); // a fifth of the trials hit a busy host
        }
        let p = Paired { subject: control.clone(), control };
        assert!(p.quiet().unwrap_err().contains("contended"));
    }

    #[test]
    fn runs_count_only_when_they_did_what_was_asked() {
        let run = |code, timed_out, out: &str| Transcript { argv: vec!["x".into()], code, timed_out, elapsed: MS(7), stdout: out.into(), stderr: String::new() };
        assert_eq!(judged(&run(Some(0), false, "hi\r\n"), "hi"), Ok(MS(7)));
        assert!(judged(&run(None, true, ""), "hi").unwrap_err().contains("timed out"));
        assert!(judged(&run(Some(1), false, "hi"), "hi").is_err(), "a refused run is no sample");
        assert!(judged(&run(Some(0), false, "denied"), "hi").is_err(), "the walled echo must really echo");
    }

    #[test]
    fn bulk_and_small_requests_check_what_comes_back() {
        let server = echo_server();
        assert!(bulk(server).is_ok());
        assert!(small(server).is_ok());
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap(); // dropped: nothing listens
        assert!(small(closed).is_err(), "a closed port is an error, not a sample");
    }

    #[test]
    fn the_child_counter_sees_a_started_process() {
        let before = children_now();
        let (_, peak, looks) = counting_children(|| {
            let mut cmd = if cfg!(windows) { Command::new("cmd") } else { Command::new("sleep") };
            if cfg!(windows) { cmd.args(["/c", "ping -n 3 127.0.0.1 >NUL"]); } else { cmd.arg("2"); }
            let mut child = ChildGuard::spawn(cmd.stdout(Stdio::null())).expect("a child");
            std::thread::sleep(Duration::from_millis(1500));
            let _ = child.0.kill();
        });
        assert!(looks > 0 && peak > before, "the counter missed a live child ({before} -> {peak}, {looks} looks)");
    }

    #[test]
    fn the_spin_control_takes_measurable_time() {
        assert!(spin().unwrap() > Duration::ZERO);
    }

    /// The live cases time the product: no local stand-ins, no hand-made rules or relay spec.
    #[test]
    fn no_live_case_reads_a_fixture_relay_or_policy() {
        let source = include_str!("speed.rs").replace("\r\n", "\n");
        let live = &source[..source.find("// ── the measurement itself").expect("the section marker")];
        for stand_in in ["relay_spec", "sandbox-relay", "serde_json::from_value", "fixtures::", "probe_policy", "echo_server", "Policy {"] {
            assert!(!live.contains(stand_in), "a live case uses the stand-in `{stand_in}`");
        }
        for product in ["walls::rules_in(", "walls::policy::policy_for(", "level::level()", "relay::Relays::new(", "relay::Vm {", "adapter.wrap("] {
            assert!(live.contains(product), "the live cases no longer time `{product}`");
        }
    }

    #[test]
    fn the_harness_finds_these_cases() {
        let step = crate::STEPS.iter().find(|s| s.id == "S9.11").expect("S9.11 in STEPS");
        assert_eq!(step.filters, ["speed::"]);
        let source = include_str!("speed.rs").replace("\r\n", "\n");
        for case in CASES {
            let name = case.strip_prefix("speed::").expect("speed:: prefix");
            assert!(source.contains(&format!("#[ignore]\nfn {name}()")), "{case} is listed but not an ignored case here");
        }
        assert_eq!(source.matches("#[ignore]\nfn speed_").count(), CASES.len(), "every live case is listed in CASES");
    }
}
