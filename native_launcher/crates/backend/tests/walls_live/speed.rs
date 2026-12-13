//! S9.11: launch speed with the walls on (filter `speed::`, step S9.11 in `STEPS`).
//!
//! ```text
//! WALLS_LIVE_STEP=S9.11 cargo test -p backend --release --test walls_live -- --ignored --exact launch --nocapture
//! cargo test -p backend --release --test walls_live -- --ignored speed::   # the same cases by hand
//! ```
//!
//! Every budget is a median of [`TRIALS`] matched trials: the unwalled control and the
//! walled subject run one after the other, the order flipping each trial (ABBA) so drift
//! hits both, after [`WARMUP`] discarded rounds. When the control itself is noisy the
//! host is busy and the case fails as `unmeasured: …` (rerun on an idle PC), never as a
//! budget miss. A PC whose native walls fail their self-test skips with the reason.
//!
//! The idle half of S9.11 (no helper, relay or engine at rest; the machine stops within
//! the idle time plus a minute) is `tests/perf/test_process_budgets.py -k sandbox`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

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
const RULES: Duration = Duration::from_millis(20);
const RELAY_MB_PER_S: f64 = 50.0;
const RELAY_EXTRA: Duration = Duration::from_millis(5);
const RELAY_BULK: usize = 10 * 1024 * 1024;
const RELAY_SMALL: usize = 100;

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
        format!("control median {:?}, walled median {:?}, +{:?} over {} trials", median(&self.control), median(&self.subject), self.extra(), self.subject.len())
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

// ── fixtures ────────────────────────────────────────────────────────────────────────

/// One walled sandbox's data root, this OS's walls and rules granting `worktrees` folders.
struct Walled {
    root: DataRoot,
    adapter: &'static dyn Adapter,
    policy: Policy,
    worktrees: Vec<PathBuf>,
}

/// `None` (with the reason printed) when this PC's native walls fail their self-test.
/// A build with no walls registered fails: that is the product missing, not the PC.
fn walled(label: &str, worktrees: usize) -> Option<Walled> {
    support::host_or_skip(ANY_HOST)?;
    let os = Os::host().expect("walls_live runs on Windows, macOS and Linux");
    let adapter = walls::adapter_for(os).unwrap_or_else(|why| panic!("{label}: {why}"));
    let root = DataRoot::new(label).expect("data root");
    let mut rw = Vec::new();
    let mut ro = Vec::new();
    for i in 0..worktrees {
        let (repo, tree) = (root.path().join(format!("repo{i}")), root.path().join(format!("work{i}")));
        std::fs::create_dir_all(repo.join(".git")).expect("repo");
        std::fs::create_dir_all(&tree).expect("worktree");
        ro.push(repo.join(".git"));
        rw.push(tree);
    }
    let policy = policy(&root, rw.clone(), ro);
    if let Err(why) = adapter.probe(&policy) {
        eprintln!("walls-live: skipped, the native walls fail their self-test on this PC: {why}");
        return None;
    }
    Some(Walled { root, adapter, policy, worktrees: rw })
}

/// Rules through their JSON form (the one `DUCKY_WALLS_POLICY` carries), so a changed
/// shape fails here at run time with serde's message instead of breaking every build.
fn policy(root: &DataRoot, rw: Vec<PathBuf>, ro: Vec<PathBuf>) -> Policy {
    let value = serde_json::json!({
        "v": walls::POLICY_VERSION,
        "container": format!("ducky-sbx-speed-{}", std::process::id()),
        "rw": rw, "ro": ro, "deny": [root.outside()], "list": [],
        "egress": false, "lan": false, "loopback": "closed", "deny_ports": [],
        "windows": false, "env_keep": ["PATH", "SystemRoot", "ComSpec", "PATHEXT"],
        "pidfile": null, "trace": false,
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("the speed fixture's rules no longer parse: {e}"))
}

/// `echo hi` on this OS, run in `cwd`.
fn echo(cwd: PathBuf) -> CommandSpec {
    let (program, args) = if cfg!(windows) {
        (std::env::var_os("ComSpec").map(PathBuf::from).unwrap_or_else(|| "cmd.exe".into()), vec!["/c", "echo", "hi"])
    } else {
        (PathBuf::from("/bin/echo"), vec!["hi"])
    };
    CommandSpec { program, args: args.into_iter().map(String::from).collect(), cwd, env: vec![] }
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
    let Some(w) = walled(case, 1) else { return };
    let spec = echo(w.worktrees[0].clone());
    let wrap = w.adapter.wrap(&spec, &Inherit::default(), &w.policy).unwrap_or_else(|why| panic!("{case}: wrap refused: {why}"));
    let paired = measured_or_fail(
        case,
        paired(
            TRIALS,
            WARMUP,
            || {
                let mut cmd = w.root.command(&spec.program);
                cmd.args(&spec.args).current_dir(&spec.cwd);
                judged(&support::run_with_timeout(&mut cmd, RUN_TIMEOUT).map_err(|e| e.to_string())?, "hi")
            },
            || judged(&support::run_with_timeout(&mut wrapped(&w.root, &wrap), RUN_TIMEOUT).map_err(|e| e.to_string())?, "hi"),
        ),
    );
    within(case, "walled echo adds", paired.extra(), ECHO_EXTRA);
}

/// S9.11.2: deciding the level (probe plus self-test) takes at most 2 s, measured as a
/// cold `Ducky-Backend sandbox-check` that must write its report.
#[test]
#[ignore]
fn speed_the_level_is_decided_once() {
    let case = "speed_the_level_is_decided_once";
    let Some(w) = walled(case, 1) else { return };
    let report = w.root.path().join("check.json");
    let times = sampled(TRIALS, WARMUP, || {
        let _ = std::fs::remove_file(&report); // stale: each run must write its own
        let mut cmd = w.root.command(backend_exe());
        cmd.args(["sandbox-check", "--out"]).arg(&report);
        let run = support::run_with_timeout(&mut cmd, RUN_TIMEOUT).map_err(|e| e.to_string())?;
        if run.code == Some(i32::from(backend::cli::EXIT_UNAVAILABLE)) {
            return Err(format!("sandbox-check is not wired in this build\n{}", run.text()));
        }
        if run.timed_out || !run.ok() {
            return Err(format!("sandbox-check failed on a PC whose walls pass their self-test\n{}", run.text()));
        }
        if !report.is_file() {
            return Err(format!("sandbox-check wrote no report to {}\n{}", report.display(), run.text()));
        }
        Ok(run.elapsed)
    })
    .unwrap_or_else(|why| panic!("{case}: {why}"));
    within(case, "first level decision (cold process) median", median(&times), LEVEL_FIRST);
    // ponytail: the cached half (every later `level()` under 1 ms) needs `walls::level`,
    // gated in src/sandbox/walls.rs; time it here in-process once it is public.
    eprintln!("speed: {case}: unmeasured: later level() calls (walls::level is not public in this build)");
}

/// S9.11.3: the rules for a sandbox with three worktrees, and the launch built from
/// them, take under 20 ms: no self-test or process start per call.
#[test]
#[ignore]
fn speed_rules_are_cheap() {
    let case = "speed_rules_are_cheap";
    let Some(w) = walled(case, 3) else { return };
    let spec = echo(w.worktrees[0].clone());
    let times = sampled(TRIALS, WARMUP, || {
        let started = Instant::now();
        let text = serde_json::to_string(&w.policy).map_err(|e| e.to_string())?;
        let back: Policy = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        w.adapter.wrap(&spec, &Inherit::default(), &back)?;
        Ok(started.elapsed())
    })
    .unwrap_or_else(|why| panic!("{case}: {why}"));
    within(case, "rules and launch for three worktrees, median", median(&times), RULES);
    within(case, "slowest of them", *times.iter().max().unwrap(), RULES * 2);
    // ponytail: "starts no process" rests on the time bound until `policy_for` is public.
}

/// What the relay's target answers: `B` + bytes → their count; `E` + 64 bytes → them back.
fn target_server() -> (SocketAddr, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("target listener");
    let addr = listener.local_addr().unwrap();
    let serve = std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { break };
            let mut mode = [0u8; 1];
            if conn.read_exact(&mut mode).is_err() {
                continue;
            }
            match mode[0] {
                b'B' => {
                    let n = std::io::copy(&mut conn, &mut std::io::sink()).unwrap_or(0);
                    let _ = conn.write_all(&n.to_le_bytes());
                }
                b'E' => {
                    let mut buf = [0u8; 64];
                    if conn.read_exact(&mut buf).is_ok() {
                        let _ = conn.write_all(&buf);
                    }
                }
                b'Q' => break, // the case is done
                _ => {}
            }
        }
    });
    (addr, serve)
}

fn bulk(to: SocketAddr) -> Result<Duration, String> {
    let started = Instant::now();
    let mut conn = TcpStream::connect_timeout(&to, RUN_TIMEOUT).map_err(|e| format!("connect {to}: {e}"))?;
    conn.set_read_timeout(Some(RUN_TIMEOUT)).ok();
    conn.write_all(b"B").map_err(|e| e.to_string())?;
    let chunk = vec![0x5au8; 64 * 1024];
    for _ in 0..RELAY_BULK / chunk.len() {
        conn.write_all(&chunk).map_err(|e| e.to_string())?;
    }
    conn.shutdown(std::net::Shutdown::Write).map_err(|e| e.to_string())?;
    let mut count = [0u8; 8];
    conn.read_exact(&mut count).map_err(|e| format!("no byte count back: {e}"))?;
    let got = u64::from_le_bytes(count);
    if got != RELAY_BULK as u64 {
        return Err(format!("the target got {got} of {RELAY_BULK} bytes"));
    }
    Ok(started.elapsed())
}

fn small(to: SocketAddr) -> Result<Duration, String> {
    let started = Instant::now();
    let mut conn = TcpStream::connect_timeout(&to, RUN_TIMEOUT).map_err(|e| format!("connect {to}: {e}"))?;
    conn.set_read_timeout(Some(RUN_TIMEOUT)).ok();
    let sent = [0xa5u8; 64];
    conn.write_all(b"E").and_then(|_| conn.write_all(&sent)).map_err(|e| e.to_string())?;
    let mut back = [0u8; 64];
    conn.read_exact(&mut back).map_err(|e| format!("no echo back: {e}"))?;
    if back != sent {
        return Err("the echo came back changed".into());
    }
    Ok(started.elapsed())
}

/// A loopback port free right now.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).expect("free port")
}

/// The forward's spec for `sandbox-relay --spec`.
/// ponytail: the spec's shape is S3.6's; this names the two fields one forward needs.
/// Change it here when the relay owner publishes the real shape.
fn relay_spec(listen: SocketAddr, target: SocketAddr) -> serde_json::Value {
    serde_json::json!({ "v": 1, "forwards": [{ "listen": listen.to_string(), "target": target.to_string() }] })
}

/// S9.11.4: 10 MB through a forward at 50 MB/s or more; 100 small requests at most 5 ms
/// each slower than direct.
#[test]
#[ignore]
fn speed_the_relay_is_not_a_bottleneck() {
    let case = "speed_the_relay_is_not_a_bottleneck";
    let Some(w) = walled(case, 1) else { return };
    let (target, serve) = target_server();
    let listen: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let spec_path = w.root.path().join("relay.json");
    std::fs::write(&spec_path, relay_spec(listen, target).to_string()).expect("relay spec");
    let log = w.root.path().join("relay.log");
    let mut cmd = w.root.command(backend_exe());
    cmd.args(["sandbox-relay", "--spec"]).arg(&spec_path).stdin(std::process::Stdio::null());
    cmd.stdout(std::fs::File::create(&log).unwrap()).stderr(std::fs::File::create(w.root.path().join("relay.err")).unwrap());
    let mut relay = ChildGuard::spawn(&mut cmd).expect("start sandbox-relay");
    let tail = |w: &Walled| std::fs::read_to_string(w.root.path().join("relay.err")).unwrap_or_default();

    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect_timeout(&listen, Duration::from_millis(200)).is_err() {
        if let Ok(Some(status)) = relay.0.try_wait() {
            let why = if status.code() == Some(i32::from(backend::cli::EXIT_UNAVAILABLE)) { "sandbox-relay is not wired in this build" } else { "sandbox-relay exited" };
            panic!("{case}: {why} ({status})\n{}", tail(&w));
        }
        assert!(Instant::now() < deadline, "{case}: the relay never listened on {listen}\n{}", tail(&w));
        std::thread::sleep(Duration::from_millis(50));
    }

    let bulk_times = sampled(TRIALS, WARMUP, || bulk(listen)).unwrap_or_else(|why| panic!("{case}: bulk: {why}\n{}", tail(&w)));
    let mb_per_s = RELAY_BULK as f64 / (1024.0 * 1024.0) / median(&bulk_times).as_secs_f64();
    eprintln!("speed: {case}: 10 MB through the relay at {mb_per_s:.0} MB/s (budget {RELAY_MB_PER_S:.0})");
    assert!(mb_per_s >= RELAY_MB_PER_S, "{case}: relay at {mb_per_s:.0} MB/s, under {RELAY_MB_PER_S:.0} MB/s");

    let smalls = measured_or_fail(case, paired(RELAY_SMALL, WARMUP, || small(target), || small(listen)));
    within(case, "small request through the relay adds", smalls.extra(), RELAY_EXTRA);

    let _ = TcpStream::connect(target).and_then(|mut c| c.write_all(b"Q"));
    let _ = serve.join();
    assert!(relay.0.try_wait().ok().flatten().is_none(), "{case}: the relay died during the run\n{}", tail(&w));
}

// ── the measurement itself (plain `cargo test`) ─────────────────────────────────────

mod math {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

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
    fn the_relay_fixture_answers_bulk_and_small_requests() {
        let (target, serve) = target_server();
        assert!(bulk(target).is_ok());
        assert!(small(target).is_ok());
        TcpStream::connect(target).unwrap().write_all(b"Q").unwrap();
        serve.join().unwrap();
        assert!(small(target).is_err(), "a closed target is an error, not a sample");
    }

    #[test]
    fn the_harness_finds_these_cases() {
        let step = crate::STEPS.iter().find(|s| s.id == "S9.11").expect("S9.11 in STEPS");
        assert_eq!(step.filters, ["speed::"]);
        assert!(!CASES.is_empty() && CASES.iter().all(|c| c.starts_with("speed::speed_")));
    }
}
