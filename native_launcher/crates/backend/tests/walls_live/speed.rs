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
//!
//! `leak_…` (CI filter `speed::leak_`): the native walls path driven through the real
//! `Ducky-Backend` in the run's own data folder (`services::Fixture`) many times over.
//! Repeated walled commands, terminals, relay requests and open/clear cycles must leave
//! the backend's memory, threads, handles, sockets and children where they were. Only the
//! memory number may come out `unmeasured: host contended`; leftovers are always judged.

use std::collections::BTreeSet;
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

use serde_json::{json, Value};

use super::services::{Answer, Fixture};
use super::support::{self, ChildGuard, DataRoot, Transcript, ANY_HOST};

/// The live cases here, for the harness (`speed::` matches all of them, `speed::leak_` the
/// leak cases). `speed::loop_child` is a helper (the harness's `::loop_child`), not a case.
pub const CASES: &[&str] = &[
    "speed::speed_a_walled_echo_adds_little",
    "speed::speed_the_level_is_decided_once",
    "speed::speed_rules_are_cheap",
    "speed::speed_the_relay_is_not_a_bottleneck",
    "speed::leak_walled_commands_return_to_baseline",
    "speed::leak_terminals_leave_nothing",
    "speed::leak_relay_sockets_close",
    "speed::leak_open_clear_cycles",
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

/// The backend this test binary was built with, or the one `WALLS_LIVE_BACKEND` names.
fn backend_exe() -> PathBuf {
    std::env::var_os("WALLS_LIVE_BACKEND").map_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_Ducky-Backend")), PathBuf::from)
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

// ── native leak cases (CI: speed::leak_) ────────────────────────────────────────────

const MIB: u64 = 1024 * 1024;
const LEAK_WARMUP: usize = 20;
const LEAK_RUNS: usize = 200;
/// First and last this many settled samples are compared.
const LEAK_WINDOW: usize = 10;
const LEAK_GROWTH: u64 = 32 * MIB;
/// The backend is asked what its memory is after every this many runs.
const LEAK_ASK_EVERY: usize = 5;
/// A climb of this much in every quarter of the run is a leak: of memory in use, and of memory
/// outside the heap.
const IN_USE_CLIMB: u64 = MIB / 2;
const OUTSIDE_CLIMB: u64 = MIB;
/// Stores that fill up to a limit of their own, in MB: judged by it, not by a climb. The events
/// kept for the windows (4,000 of them, `api/push.rs`) filled for the first 1,280 runs and were
/// taken for a leak on an Intel Mac; over 1,600 runs the rest stays flat (Dec 2026).
const LIMITED_STORES: [(&str, f64); 2] = [("the database (pages and statements)", 40.0), ("events for the windows", 16.0)];
const TERMINALS: usize = 50;
const RELAY_REQUESTS: usize = 200;
const CYCLES: usize = 30;
/// How long after a command, a close or the last request things must have ended.
const SETTLE: Duration = Duration::from_secs(5);
const LEAK_CALL: Duration = Duration::from_secs(120);
/// Threads, handles (open files on unix) and sockets the backend may hold above its warm-up
/// level after settling: its pools, not one per run.
const THREAD_SLACK: u32 = 2;
const FILE_SLACK: u32 = 16;
const SOCKET_SLACK: usize = 2;
/// What `loop_child` answers; the relay case looks for it in `sandbox_http`'s answer.
const LOOP_BODY: &str = "walls-live-loop";
const LOOP_ENV: &str = "WALLS_LIVE_LOOP_CHILD";

/// One settled look at the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub private: u64,
    pub threads: u32,
    /// Handles on Windows, open files on unix.
    pub files: u32,
}

fn median_u64(samples: &[u64]) -> u64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

/// Private memory over a run: the last [`LEAK_WINDOW`] samples' median at most
/// [`LEAK_GROWTH`] above the first's. What the allocator keeps free counts here only.
pub fn judge_memory(series: &[u64]) -> Result<String, String> {
    if series.len() < LEAK_WINDOW * 2 {
        return Err(format!("only {} memory samples", series.len()));
    }
    let (first, last) = (median_u64(&series[..LEAK_WINDOW]), median_u64(&series[series.len() - LEAK_WINDOW..]));
    let growth = last.saturating_sub(first);
    if growth > LEAK_GROWTH {
        return Err(format!("private memory grew {} MiB ({} -> {} MiB; budget {} MiB)", growth / MIB, first / MIB, last / MIB, LEAK_GROWTH / MIB));
    }
    Ok(format!("private memory {} -> {} MiB over {} samples", first / MIB, last / MIB, series.len()))
}

/// `what` over a run: no climb of `climb` in every quarter of it.
pub fn judge_climb(what: &str, series: &[u64], climb: u64) -> Result<String, String> {
    if series.len() < LEAK_WINDOW * 2 {
        return Err(format!("only {} samples of {what}", series.len()));
    }
    let q = series.len() / 4;
    let quarters: Vec<u64> = (0..4).map(|i| median_u64(&series[i * q..(i + 1) * q])).collect();
    let shown = format!("{:?} KiB", quarters.iter().map(|m| m / 1024).collect::<Vec<_>>());
    if quarters.windows(2).all(|w| w[1] >= w[0] + climb) {
        return Err(format!("{what} climbs every quarter: {shown}"));
    }
    Ok(format!("{what} by quarter: {shown}"))
}

/// `ducky_memory_report`'s backend part as bytes: in use without the [`LIMITED_STORES`], and
/// what is not the heap's (the allocator's free part is in neither).
pub fn split_memory(backend: &Value) -> Result<(u64, u64), String> {
    let mb = |value: &Value| value.as_f64().ok_or_else(|| format!("no number in {backend}"));
    let mut used = mb(&backend["heap"]["used_mb"])?;
    for (store, limit) in LIMITED_STORES {
        let row = backend["stores"].as_array().into_iter().flatten().find(|row| row["name"] == store);
        let held = row.map_or(Ok(0.0), |row| mb(&row["mb"]))?;
        if held > limit {
            return Err(format!("{store}: {held} MB, its limit is {limit} MB"));
        }
        used -= held;
    }
    let outside = mb(&backend["process"]["private_mb"])? - mb(&backend["heap"]["committed_mb"])?;
    Ok([used, outside].map(|mb| (mb.max(0.0) * MIB as f64) as u64).into())
}

/// Threads and handles (open files) back at the warm-up level, give or take the pools.
pub fn judge_back(warm: Sample, end: Sample) -> Result<(), String> {
    if end.threads > warm.threads + THREAD_SLACK {
        return Err(format!("threads {} after warm-up, {} at the end", warm.threads, end.threads));
    }
    if end.files > warm.files + FILE_SLACK.max(warm.files / 20) {
        return Err(format!("handles/open files {} after warm-up, {} at the end", warm.files, end.files));
    }
    Ok(())
}

/// Processes in `now` that were not in `base`.
pub fn leftovers(base: &BTreeSet<i64>, now: &BTreeSet<i64>) -> Vec<i64> {
    now.difference(base).copied().collect()
}

/// The leftovers still there at a second look (`again`): the backend's own short look at the
/// system (a `ps`, a `sysctl`) is gone by then, a leak is not.
pub fn lasting(left: Vec<i64>, again: impl FnOnce() -> BTreeSet<i64>) -> Vec<i64> {
    if left.is_empty() {
        return left;
    }
    let again = again();
    left.into_iter().filter(|pid| again.contains(pid)).collect()
}

/// Why the memory number can't be trusted: the spin control slowed down a lot.
pub fn host_busy(spins: &[Duration]) -> Option<String> {
    if spins.len() < LEAK_WINDOW {
        return None;
    }
    let (mid, high) = (median(spins), percentile(spins, 90));
    (high > mid * 3 + Duration::from_millis(1)).then(|| format!("host contended: the spin control's p90 {high:?} against its median {mid:?}"))
}

/// `*.pid` files under `dir`.
pub fn pid_files(dir: &Path) -> Vec<PathBuf> {
    let (mut found, mut todo) = (Vec::new(), vec![dir.to_path_buf()]);
    while let Some(dir) = todo.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => todo.push(path),
                Ok(_) if path.extension().is_some_and(|e| e == "pid") => found.push(path),
                _ => {}
            }
        }
    }
    found
}

/// The first number under `key` anywhere in `value` (a number or a numeric string).
pub fn find_number(value: &Value, key: &str) -> Option<u64> {
    match value {
        Value::Object(map) => map.get(key).and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok())).or_else(|| map.values().find_map(|v| find_number(v, key))),
        Value::Array(items) => items.iter().find_map(|v| find_number(v, key)),
        _ => None,
    }
}

/// The run's backend: this process's newest `Ducky-Backend` descendant.
fn backend_pid() -> i64 {
    let me = i64::from(std::process::id());
    let table = backend::proc::table();
    backend::proc::tree(&table, me)
        .into_iter()
        .filter(|pid| table[pid].name.to_ascii_lowercase().starts_with("ducky-backend"))
        .max_by(|a, b| table[a].started.total_cmp(&table[b].started))
        .expect("the run's Ducky-Backend is not among this test's processes")
}

/// The backend's descendants (itself aside).
fn tree_of(pid: i64) -> BTreeSet<i64> {
    let table = backend::proc::table();
    backend::proc::tree(&table, pid).into_iter().filter(|p| *p != pid).collect()
}

fn describe(pids: &[i64]) -> String {
    let table = backend::proc::table();
    pids.iter().map(|p| format!("{p} {}", table.get(p).map_or("(gone)", |proc| proc.name.as_str()))).collect::<Vec<_>>().join(", ")
}

fn open_files(pid: i64, proc: &backend::proc::Proc) -> u32 {
    if cfg!(windows) {
        proc.handles
    } else if cfg!(target_os = "linux") {
        std::fs::read_dir(format!("/proc/{pid}/fd")).map(|d| d.count() as u32).unwrap_or(0)
    } else {
        let listed = Command::new("lsof").args(["-n", "-p", &pid.to_string()]).stderr(Stdio::null()).output();
        listed.map(|o| String::from_utf8_lossy(&o.stdout).lines().count().saturating_sub(1) as u32).unwrap_or(0)
    }
}

/// Linux: the backend's threads by name, most first (`/proc/<pid>/task/*/comm`), so a thread
/// leak names its source. Empty elsewhere.
fn thread_names(pid: i64) -> String {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return String::new() };
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for task in tasks.flatten() {
        let name = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        *counts.entry(name.trim().to_string()).or_default() += 1;
    }
    let mut named: Vec<_> = counts.into_iter().collect();
    named.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    named.iter().map(|(name, n)| format!("{name} x{n}")).collect::<Vec<_>>().join(", ")
}

fn sample(pid: i64) -> Sample {
    let table = backend::proc::table();
    let proc = table.get(&pid).unwrap_or_else(|| panic!("the backend ({pid}) is gone"));
    Sample { private: proc.private, threads: proc.threads, files: open_files(pid, proc) }
}

/// TCP sockets the backend holds (the product's own count).
fn sockets(pid: i64) -> usize {
    backend::sandbox::programs::sockets_by_pid().get(&pid).copied().unwrap_or(0)
}

/// AppContainer profiles whose moniker names Ducky (Windows; 0 elsewhere).
fn ducky_profiles() -> usize {
    if !cfg!(windows) {
        return 0;
    }
    let key = r"HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Mappings";
    let listed = Command::new("reg").args(["query", key, "/s", "/v", "Moniker"]).stderr(Stdio::null()).output();
    let text = listed.map(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase()).unwrap_or_default();
    text.lines().filter(|l| l.contains("moniker") && l.contains("ducky")).count()
}

/// The data folder the run's backend uses (`WALLS_LIVE_DATA` moves it, as in `services`).
fn app_data(fx: &Fixture) -> PathBuf {
    std::env::var_os("WALLS_LIVE_DATA").map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir()).map(|d| d.join("UEFN-Ducky")).unwrap_or_else(|| fx.root.app_data())
}

/// Rows of the store's sandbox tables that still name `conv` (read-only look).
fn sandbox_rows(db: &Path, conv: &str) -> Result<Vec<String>, String> {
    use rusqlite::types::ValueRef;
    use rusqlite::{Connection, OpenFlags};
    if !db.is_file() {
        return Ok(Vec::new());
    }
    let e = |e: rusqlite::Error| format!("reading {}: {e}", db.display());
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).map_err(e)?;
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name LIKE '%sandbox%'")
        .map_err(e)?
        .query_map([], |row| row.get(0))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    let mut found = Vec::new();
    for table in tables {
        let mut query = conn.prepare(&format!("SELECT * FROM \"{}\"", table.replace('"', "\"\""))).map_err(e)?;
        let columns = query.column_count();
        let mut rows = query.query([]).map_err(e)?;
        while let Some(row) = rows.next().map_err(e)? {
            let names_it = (0..columns).any(|i| matches!(row.get_ref(i), Ok(ValueRef::Text(t)) if String::from_utf8_lossy(t).contains(conv)));
            if names_it {
                found.push(format!("a row in {table}"));
            }
        }
    }
    Ok(found)
}

/// The leak cases' world: native walls, one serial slot, the run's own backend.
fn leak_fixture(case: &str) -> Option<(MutexGuard<'static, ()>, Fixture)> {
    let one = serial();
    native_walls(case)?;
    let fx = Fixture::start(case)?;
    Some((one, fx))
}

/// 20 warm-ups, then 200 walled `echo hi` in one sandbox: the backend's private memory grows at
/// most 32 MiB, what it uses doesn't climb; threads and handles return to the warm-up level.
#[test]
#[ignore]
fn leak_walled_commands_return_to_baseline() {
    let case = "leak_walled_commands_return_to_baseline";
    let Some((_one, mut fx)) = leak_fixture(case) else { return };
    let sb = fx.sandbox("leak-commands");
    let pid = backend_pid();
    // Inside the walls on Windows there is no bash.
    let shell = if cfg!(windows) { "powershell" } else { "bash" };
    let run = |i: usize| {
        let reply = sb.call("sandbox_run", json!({"command": "echo hi", "shell": shell}), LEAK_CALL);
        assert!(reply.answer == Answer::Ok && reply.out().contains("hi"), "{case}: run {i}: {}", reply.text);
    };
    (0..LEAK_WARMUP).for_each(&run);
    std::thread::sleep(SETTLE);
    let warm = sample(pid);
    let (mut memory, mut spins) = (Vec::with_capacity(LEAK_RUNS), Vec::with_capacity(LEAK_RUNS));
    let (mut in_use, mut outside) = (Vec::new(), Vec::new());
    for i in 0..LEAK_RUNS {
        run(i);
        std::thread::sleep(Duration::from_millis(200)); // settled: the run's own work is done
        memory.push(sample(pid).private);
        spins.push(spin().unwrap());
        if i % LEAK_ASK_EVERY == 0 {
            let told = sb.call("ducky_memory_report", json!({}), LEAK_CALL).ok();
            let (used, rest) = split_memory(&told.value["backend"]).unwrap_or_else(|why| panic!("{case}: {why}"));
            in_use.push(used);
            outside.push(rest);
        }
    }
    std::thread::sleep(SETTLE);
    let end = sample(pid);
    eprintln!("speed: {case}: warm-up {warm:?}, end {end:?}");
    // Only this judgement may be a known issue (Windows ARM64's thread count): memory below is
    // judged either way.
    crate::known::guard(&format!("speed::{case}"), || {
        judge_back(warm, end).unwrap_or_else(|why| {
            let mut names: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
            let table = backend::proc::table();
            for child in tree_of(pid) {
                *names.entry(table.get(&child).map_or("(gone)".into(), |proc| proc.name.clone())).or_default() += 1;
            }
            panic!("{case}: {why}; threads now: {}; the backend's processes: {names:?}", thread_names(pid))
        })
    });
    match host_busy(&spins) {
        Some(why) => eprintln!("speed: {case}: unmeasured (memory only): {why}"),
        None => eprintln!("speed: {case}: {}", judge_memory(&memory).unwrap_or_else(|why| panic!("{case}: {why}"))),
    }
    // Counted by the backend itself, so a busy host changes nothing here.
    for (what, series, climb) in [("memory in use", &in_use, IN_USE_CLIMB), ("memory outside the heap", &outside, OUTSIDE_CLIMB)] {
        eprintln!("speed: {case}: {}", judge_climb(what, series, climb).unwrap_or_else(|why| panic!("{case}: {why}")));
    }
}

/// 50 times: open a walled terminal in the sandbox, run a command, close it. 5 s after each
/// close no helper, shell or child of it runs, no pid file is left, and (Windows) no extra
/// `ducky*` AppContainer profile exists.
#[test]
#[ignore]
fn leak_terminals_leave_nothing() {
    let case = "leak_terminals_leave_nothing";
    let Some((_one, mut fx)) = leak_fixture(case) else { return };
    let sb = fx.sandbox("leak-terminals");
    let pid = backend_pid();
    let (base, profiles) = (tree_of(pid), ducky_profiles());
    let shell = if cfg!(windows) { "powershell" } else { "bash" };
    for i in 0..TERMINALS {
        let open = sb.call("ducky_terminal_open", json!({"cwd": sb.work, "shell": shell, "title": format!("leak {i}")}), LEAK_CALL).ok();
        let id = open.value["session_id"].as_str().unwrap_or_else(|| panic!("{case}: open {i} named no session: {}", open.text)).to_string();
        let ran = sb.call("ducky_terminal_run", json!({"session_id": id, "command": "echo hi", "wait": true}), LEAK_CALL);
        assert!(ran.answer == Answer::Ok && ran.text.contains("hi"), "{case}: terminal {i}: {}", ran.text);
        sb.call("ducky_terminal_close", json!({"session_id": id}), LEAK_CALL).ok();
        std::thread::sleep(SETTLE);
        let left = lasting(leftovers(&base, &tree_of(pid)), || {
            std::thread::sleep(Duration::from_secs(2));
            tree_of(pid)
        });
        assert!(left.is_empty(), "{case}: terminal {i} left processes: {}", describe(&left));
        let pids = pid_files(&sb.folder);
        assert!(pids.is_empty(), "{case}: terminal {i} left pid files: {pids:?}");
        let now = ducky_profiles();
        assert!(now <= profiles, "{case}: terminal {i} left AppContainer profiles ({profiles} -> {now})");
    }
    eprintln!("speed: {case}: {TERMINALS} terminals opened, used and closed; nothing left");
}

/// A walled server (this binary's `loop_child`) answers 200 `sandbox_http` requests; the
/// backend's open sockets are back at their baseline. Skips where the relay does not run.
#[test]
#[ignore]
fn leak_relay_sockets_close() {
    let case = "leak_relay_sockets_close";
    let Some((_one, mut fx)) = leak_fixture(case) else { return };
    let sb = fx.sandbox("leak-relay");
    let pid = backend_pid();
    let exe = std::env::current_exe().expect("this test binary");
    let copy = sb.work.join(exe.file_name().expect("a file name"));
    std::fs::copy(&exe, &copy).expect("copy the server into the sandbox");
    let launched = sb
        .call("sandbox_launch", json!({"program": copy, "args": ["--ignored", "--exact", "speed::loop_child", "--nocapture"], "env": {"WALLS_LIVE_LOOP_CHILD": "1"}, "ports": ["PORT"], "name": "leak-relay"}), LEAK_CALL)
        .ok();
    let port = find_number(&launched.value, "PORT").unwrap_or_else(|| panic!("{case}: sandbox_launch named no PORT: {}", launched.text));
    let ask = || sb.call("sandbox_http", json!({"port": port, "path": "/"}), LEAK_CALL);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let first = ask();
        if first.text.contains(relay::NO_RELAY_YET) {
            return eprintln!("walls-live: skipped, the relay does not run for this PC's native walls yet (S3.6b): {}", first.text);
        }
        if first.answer == Answer::Ok && first.text.contains(LOOP_BODY) {
            break;
        }
        assert!(Instant::now() < deadline, "{case}: the walled server never answered: {}", first.text);
        std::thread::sleep(Duration::from_millis(500));
    }
    std::thread::sleep(SETTLE);
    let base = sockets(pid);
    for i in 0..RELAY_REQUESTS {
        let reply = ask();
        assert!(reply.answer == Answer::Ok && reply.text.contains(LOOP_BODY), "{case}: request {i}: {}", reply.text);
    }
    std::thread::sleep(SETTLE);
    let after = sockets(pid);
    eprintln!("speed: {case}: backend sockets {base} before, {after} after {RELAY_REQUESTS} requests");
    assert!(after <= base + SOCKET_SLACK, "{case}: the backend holds {after} sockets after the requests, {base} before");
}

/// 30 times: open a sandbox and clear it. No folder, store row or local-servers entry of a
/// cleared sandbox is left.
#[test]
#[ignore]
fn leak_open_clear_cycles() {
    let case = "leak_open_clear_cycles";
    let Some((_one, mut fx)) = leak_fixture(case) else { return };
    let data = app_data(&fx);
    for i in 0..CYCLES {
        let sb = fx.sandbox(&format!("leak-cycle-{i}"));
        let (conv, folder) = (sb.chat.conv.clone(), sb.folder.clone());
        assert!(folder.exists(), "{case}: cycle {i}: sandbox_open made no folder at {}", folder.display());
        sb.call("sandbox_clear", json!({}), LEAK_CALL).ok();
        let mut left = sandbox_rows(&data.join("ducky.db"), &conv).unwrap_or_else(|why| panic!("{case}: {why}"));
        if folder.exists() {
            left.push(format!("the folder {}", folder.display()));
        }
        if std::fs::read_to_string(data.join("sandbox-local-servers.json")).unwrap_or_default().contains(&conv) {
            left.push("its local-servers entry".into());
        }
        assert!(left.is_empty(), "{case}: cycle {i}: the cleared sandbox of {conv} left {left:?}");
    }
    eprintln!("speed: {case}: {CYCLES} open/clear cycles; nothing left");
}

/// The relay case's walled server: answers every connection with [`LOOP_BODY`]. Returns at
/// once unless the case started it (a helper, never a case: the harness's `::loop_child`).
#[test]
#[ignore]
fn loop_child() {
    let (Some(_), Ok(port)) = (std::env::var_os(LOOP_ENV), std::env::var("PORT")) else { return };
    let listener = TcpListener::bind(("127.0.0.1", port.parse::<u16>().expect("PORT"))).expect("listen on PORT");
    for mut conn in listener.incoming().flatten() {
        let mut seen = Vec::new();
        let mut buf = [0u8; 1024];
        while !seen.windows(4).any(|w| w == b"\r\n\r\n") && seen.len() < 16 * 1024 {
            match conn.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => seen.extend_from_slice(&buf[..n]),
            }
        }
        let _ = write!(conn, "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{LOOP_BODY}", LOOP_BODY.len());
    }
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
        assert!(looks > 0 && peak >= 1, "the counter missed a live child ({before} -> {peak}, {looks} looks)");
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
        let live = source.matches("#[ignore]\nfn speed_").count() + source.matches("#[ignore]\nfn leak_").count();
        assert_eq!(live, CASES.len(), "every live case is listed in CASES");
        assert_eq!(CASES.iter().filter(|c| c.starts_with("speed::leak_")).count(), 4, "the CI filter speed::leak_ selects the 4 leak cases");
        assert!(crate::HELPERS.iter().any(|h| "speed::loop_child".ends_with(h)), "loop_child is a helper, not a case");
    }

    #[test]
    fn the_leak_judge_flags_growth_and_passes_a_flat_run() {
        let flat = vec![100 * MIB; LEAK_RUNS];
        assert!(judge_memory(&flat).is_ok());
        let mut grown = flat.clone();
        grown[LEAK_RUNS / 2..].iter_mut().for_each(|m| *m += 40 * MIB);
        assert!(judge_memory(&grown).unwrap_err().contains("grew 40 MiB"));
        assert!(judge_memory(&flat[..5]).is_err(), "too few samples is no verdict");
        // 12 KiB a run, asked after every fifth: 0.6 MiB a quarter.
        let asked = |kib: u64| (0..(LEAK_RUNS / LEAK_ASK_EVERY) as u64).map(|i| 100 * MIB + i * LEAK_ASK_EVERY as u64 * kib * 1024).collect::<Vec<_>>();
        assert!(judge_climb("memory in use", &asked(12), IN_USE_CLIMB).unwrap_err().contains("memory in use climbs every quarter"));
        assert!(judge_climb("memory in use", &asked(0), IN_USE_CLIMB).is_ok());
        // A store that filled up and stays: the last quarters are level.
        let filled: Vec<u64> = asked(40).into_iter().map(|bytes| bytes.min(103 * MIB)).collect();
        assert!(judge_climb("memory in use", &filled, IN_USE_CLIMB).is_ok());
        assert!(judge_climb("memory in use", &asked(12)[..5], IN_USE_CLIMB).is_err(), "too few samples is no verdict");
    }

    #[test]
    fn a_store_with_a_limit_is_judged_by_it_and_the_rest_is_in_use() {
        let told = |events: f64| json!({"heap": {"used_mb": 20.0, "committed_mb": 26.0}, "process": {"private_mb": 37.0}, "stores": [{"name": "events for the windows", "mb": events}, {"name": "the database (pages and statements)", "mb": 2.0}]});
        assert_eq!(split_memory(&told(6.0)), Ok((12 * MIB, 11 * MIB)));
        assert!(split_memory(&told(17.0)).unwrap_err().contains("events for the windows: 17 MB, its limit is 16 MB"));
        assert!(split_memory(&json!({"heap": null})).unwrap_err().contains("no number"), "no answer is no verdict");
    }

    #[test]
    fn the_leak_judge_flags_leftovers() {
        let base: BTreeSet<i64> = [10, 11].into();
        assert!(leftovers(&base, &[10, 11].into()).is_empty());
        assert_eq!(leftovers(&base, &[10, 11, 4242].into()), vec![4242], "a leftover pid is flagged");
        assert_eq!(lasting(vec![4242, 77], || [10, 11, 4242].into()), vec![4242], "one that ended by itself is not");
        assert!(lasting(Vec::new(), || panic!("nothing left, no second look")).is_empty());
        let warm = Sample { private: 0, threads: 20, files: 300 };
        assert!(judge_back(warm, Sample { threads: 21, files: 310, ..warm }).is_ok());
        assert!(judge_back(warm, Sample { threads: 40, ..warm }).unwrap_err().contains("threads"));
        assert!(judge_back(warm, Sample { files: 900, ..warm }).unwrap_err().contains("handles"));
        let root = DataRoot::new("leak-pidfile").unwrap();
        assert!(pid_files(root.path()).is_empty());
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("a/b/helper.pid"), "4242").unwrap();
        assert_eq!(pid_files(root.path()).len(), 1, "a leftover pid file is found");
    }

    #[test]
    fn a_slowed_spin_control_marks_memory_unmeasured() {
        let steady = vec![MS(1); 20];
        assert!(host_busy(&steady).is_none());
        let mut busy = steady.clone();
        busy[16..].iter_mut().for_each(|d| *d = MS(50));
        assert!(host_busy(&busy).unwrap().contains("contended"));
    }

    #[test]
    fn ports_are_found_wherever_the_launch_answer_puts_them() {
        assert_eq!(find_number(&json!({"ports": {"PORT": 5173}}), "PORT"), Some(5173));
        assert_eq!(find_number(&json!({"env": [{"PORT": "8080"}]}), "PORT"), Some(8080));
        assert_eq!(find_number(&json!({"ok": true}), "PORT"), None);
    }
}
