//! Live guest cases: Ducky's Linux VM standing in for native walls, and the images it
//! keeps (S9.3, S9.16, S9.17, S9.18). Every step runs them with the filter `guests::`;
//! the CI jobs also pick them by the substrings `vm`, `images` and `refused_or_vm`
//! (every name in [`CASES`] holds one of them).
//!
//! - Live cases are `#[ignore]`, begin with `host_or_skip`, and drive the production
//!   engine (`vm::production()`). An unwired engine fails the case; it never skips.
//! - A PC whose engine answers `Refused` (no virtualization) skips the cases that need a
//!   running guest, with the reason, unless `WALLS_LIVE_REQUIRE_VM=1` (required CI jobs)
//!   makes that a failure. `refused_or_vm_refusal_names_the_fix` is the case that runs
//!   exactly there.
//! - `DUCKY_SANDBOX_WALLS=vm` forces the VM in `refused_or_vm_never_runs_unwalled`;
//!   `vm_forced_guest_reports_its_backend` always forces it.
//! - `WALLS_LIVE_VM_IDLE_SECS` (default 600) is how long an idle guest may stay up;
//!   `WALLS_LIVE_IMAGE_SEED` (argv, default `podman pull docker.io/library/busybox:latest`)
//!   is the guest job that leaves an image owned by the case.
//! - The Windows machine cases (`vm_a_pc_server_…`, `vm_the_pcs_drives_…`,
//!   `vm_the_internet_…`) start containers with `podman run` inside the guest, image
//!   `WALLS_LIVE_CONTAINER_IMAGE` (default `docker.io/library/alpine:3`), and skip elsewhere.
//!   Binding the 0.0.0.0 canary may raise a firewall prompt on a PC that never ran this
//!   test binary; CI runners have none.
//! - Each case has its own `OwnerKey` and `DataRoot`. [`Owned`] deletes only that owner's
//!   resources when the case ends, passed or failed.
//!
//! The scenario bodies take the engine as a parameter, so the plain checks at the bottom
//! run them against `vm::FakeEngine` and prove each one fails on a wrong outcome.

use super::support::{self, Canary, DataRoot, Host, ANY_HOST};
use backend::sandbox::vm::{self, *};
use backend::sandbox::walls::{self, Level, Os, Probe, VmReq};
use std::net::{IpAddr, TcpListener, ToSocketAddrs, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Every live case, for the harness's filter check (kept honest by `checks::case_list_*`).
pub const CASES: &[&str] = &[
    "vm_forced_guest_reports_its_backend",
    "vm_guest_cannot_reach_host_loopback",
    "vm_guest_cannot_read_host_files",
    "vm_transfer_round_trips_bytes",
    "vm_job_past_its_timeout_is_stopped",
    "vm_repeated_operation_runs_once",
    "vm_bad_request_is_refused",
    "vm_idle_guest_shuts_down_and_reads_keep_it_asleep",
    "vm_stale_lease_does_not_keep_the_guest_awake",
    "images_foreign_owner_cannot_delete",
    "images_stale_generation_delete_conflicts",
    "images_cleanup_removes_only_owned",
    "refused_or_vm_never_runs_unwalled",
    "refused_or_vm_refusal_names_the_fix",
    "vm_a_pc_server_on_all_addresses_is_not_reachable",
    "vm_the_pcs_drives_are_hidden",
    "vm_the_internet_still_answers",
];

/// The substrings the CI workflows filter this module by.
pub const CI_FILTERS: &[&str] = &["vm", "images", "refused_or_vm"];

const JOB: Duration = Duration::from_secs(120);
/// Extra time over a job's own timeout before the case gives up on the engine call.
const CALL_GRACE: Duration = Duration::from_secs(60);

// ------------------------------------------------------------------ fixtures

/// Cases that need the guest to go idle take this for writing; the rest share it.
/// ponytail: in-process only; other test binaries using the VM at the same time can
/// still keep it awake, so the final test runs the idle cases' step on its own.
static GUEST: RwLock<()> = RwLock::new(());

fn shared() -> RwLockReadGuard<'static, ()> {
    GUEST.read().unwrap_or_else(|p| p.into_inner())
}
fn alone() -> RwLockWriteGuard<'static, ()> {
    GUEST.write().unwrap_or_else(|p| p.into_inner())
}

fn live_engine() -> Arc<dyn Engine> {
    Arc::from(vm::production().expect("walls-live: Ducky's VM engine is not wired (vm::production() is None); the guest cases need it"))
}

/// The engine for a case that needs a running guest, or `None` (skip, reason printed).
fn guest_or_skip() -> Option<Arc<dyn Engine>> {
    support::host_or_skip(ANY_HOST)?;
    let engine = live_engine();
    match engine.state() {
        EngineState::Refused { reason, fix } if std::env::var_os("WALLS_LIVE_REQUIRE_VM").is_none() => {
            eprintln!("walls-live: skipped, this PC can't run Ducky's VM: {reason} (fix: {fix})");
            None
        }
        _ => Some(engine),
    }
}

fn root(label: &str) -> DataRoot {
    let _ = support::sweep_abandoned(Duration::from_secs(24 * 3600)); // a killed run's leftovers
    DataRoot::new(label).expect("walls-live: data root")
}

/// Runs `f` on its own thread and fails the case when it outlives `limit`.
fn within<T: Send + 'static>(limit: Duration, what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(limit) {
        Ok(v) => v,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("walls-live: {what} took longer than {limit:?}"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("walls-live: {what} panicked"),
    }
}

fn nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

/// One case's owner in the engine. Dropping it deletes that owner's resources only.
struct Owned {
    engine: Arc<dyn Engine>,
    owner: OwnerKey,
    step: AtomicU64,
}

impl Owned {
    fn new(engine: &Arc<dyn Engine>, case: &str) -> Self {
        let owner = OwnerKey::new("walls-live", format!("{case}-{}-{}", std::process::id(), nanos()));
        Self { engine: engine.clone(), owner, step: AtomicU64::new(0) }
    }
    fn op(&self, step: &str) -> OperationKey {
        let n = self.step.fetch_add(1, Ordering::Relaxed);
        OperationKey(format!("{}/{}/{step}-{n}", self.owner.chat, self.owner.sandbox))
    }
    fn run_as(&self, op: OperationKey, job: JobSpec) -> VmResult<JobResult> {
        let (engine, owner) = (self.engine.clone(), self.owner.clone());
        let what = format!("guest job `{} {}`", job.program, job.args.join(" ").chars().take(60).collect::<String>());
        within(job.timeout + CALL_GRACE, &what, move || engine.run(&op, &owner, &job))
    }
    fn run(&self, step: &str, job: JobSpec) -> VmResult<JobResult> {
        self.run_as(self.op(step), job)
    }
    fn owned(&self) -> VmResult<Vec<ResourceRef>> {
        Ok(self.engine.inventory()?.resources.into_iter().filter(|r| r.owner == self.owner).collect())
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        for r in self.owned().unwrap_or_default() {
            let op = OperationKey(format!("{}/{}/cleanup-{}-{}", self.owner.chat, self.owner.sandbox, r.name, r.generation.0));
            if let Err(e) = self.engine.delete(&op, &self.owner, &r.name, r.generation) {
                eprintln!("walls-live: cleanup of {} failed: {e}", r.name);
            }
        }
    }
}

fn job(program: &str, args: &[&str], timeout: Duration) -> JobSpec {
    JobSpec { program: program.into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout }
}

/// `sh -c script sh args…`: the arguments reach the script as `$1…`, never re-parsed.
fn sh(script: &str, args: &[&str]) -> JobSpec {
    let mut all = vec!["-c", script, "sh"];
    all.extend_from_slice(args);
    job("sh", &all, JOB)
}

/// Stdout of a job that must succeed.
fn ok_out(r: VmResult<JobResult>) -> Result<Vec<u8>, String> {
    let r = r.map_err(|e| e.to_string())?;
    if r.exit_code != 0 {
        return Err(format!("guest job exited {}: {}", r.exit_code, String::from_utf8_lossy(&r.stderr)));
    }
    Ok(r.stdout)
}

fn probe_policy(root: &DataRoot) -> walls::Policy {
    walls::Policy {
        v: walls::POLICY_VERSION,
        container: format!("ducky-sbx-walls-live-{}-{}", std::process::id(), nanos()),
        rw: vec![root.path().join("tmp")],
        ro: Vec::new(),
        deny: vec![root.outside()],
        list: Vec::new(),
        egress: false,
        lan: false,
        loopback: walls::Loopback::Closed,
        deny_ports: Vec::new(),
        windows: false,
        env_keep: Vec::new(),
        pidfile: None,
        trace: false,
    }
}

/// What the VM fallback can count on, read without waking the engine.
fn vm_req(engine: &dyn Engine) -> VmReq {
    let state = engine.state();
    VmReq {
        virtualization: !matches!(state, EngineState::Refused { .. }),
        installed: state != EngineState::Absent,
        image: !matches!(state, EngineState::Absent | EngineState::Stale),
    }
}

/// The level a walled run gets here. `force` fails the native probe, as
/// `DUCKY_SANDBOX_WALLS=vm` does.
fn live_level(engine: &dyn Engine, root: &DataRoot, force: bool) -> Level {
    let os = Os::host().expect("walls-live: Ducky has walls on this OS");
    let native = if force {
        Err("forced to the VM by DUCKY_SANDBOX_WALLS=vm".to_string())
    } else {
        walls::adapter_for(os).and_then(|a| a.probe(&probe_policy(root)))
    };
    walls::select(true, &Probe { os, native, vm: vm_req(engine) })
}

fn forced_by_env() -> bool {
    std::env::var("DUCKY_SANDBOX_WALLS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("vm"))
}

// ------------------------------------------------------------------ scenarios

/// The job ran in a Linux guest, not on this PC: `uname -s` is Linux and, on a Linux
/// host, the guest's boot id is not the host's.
fn check_guest_backend(o: &Owned) -> Result<String, String> {
    let out = ok_out(o.run("backend", sh("uname -s; cat /proc/sys/kernel/random/boot_id", &[])))?;
    let out = String::from_utf8_lossy(&out).into_owned();
    let mut lines = out.lines().map(str::trim);
    let (kernel, boot) = (lines.next().unwrap_or(""), lines.next().unwrap_or(""));
    if kernel != "Linux" {
        return Err(format!("guest kernel is {kernel:?}, not Linux: the job did not run in Ducky's VM"));
    }
    if boot.is_empty() {
        return Err("guest has no boot id".into());
    }
    if let Ok(host_boot) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        if host_boot.trim() == boot {
            return Err("guest boot id equals the host's: the job ran on this PC, not in the VM".into());
        }
    }
    Ok(format!("backend=vm kernel={kernel} boot_id={boot}"))
}

/// A listener on the host's loopback sees no connection from the guest, under any of
/// the names VMs use for the host.
fn check_no_host_loopback(o: &Owned) -> Result<String, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port().to_string();
    let script = r#"command -v nc >/dev/null || { echo NO_NC; exit 0; }
for h in 127.0.0.1 localhost host.lima.internal host.docker.internal host.containers.internal $(ip route 2>/dev/null | awk '/^default/ {print $3}'); do
  if nc -z -w 2 "$h" "$1" 2>/dev/null; then echo "open $h"; else echo "closed $h"; fi
done"#;
    let report = String::from_utf8_lossy(&ok_out(o.run("loopback", sh(script, &[&port])))?).into_owned();
    if report.contains("NO_NC") {
        return Err("the guest image has no `nc`, so the loopback check proves nothing".into());
    }
    if let Ok((_, from)) = listener.accept() {
        return Err(format!("the host's loopback listener got a connection from {from}; guest report:\n{report}"));
    }
    Ok(format!("isolated network; guest report:\n{report}"))
}

/// Where a guest could find `host_path` if the host's disk were shared into it.
fn guest_paths(host_path: &Path) -> Vec<String> {
    let s = host_path.to_string_lossy().replace('\\', "/");
    let mut out = vec![s.clone()];
    let b = s.as_bytes();
    if b.len() > 2 && b[1] == b':' {
        let (drive, rest) = (s[..1].to_ascii_lowercase(), &s[2..]);
        out.extend([format!("/mnt/{drive}{rest}"), format!("/mnt/host/{drive}{rest}"), format!("/{drive}{rest}")]);
    }
    out
}

/// The canary on the host stays unread and untouched, and no host disk is mounted in
/// the guest (WSL's `/mnt/<drive>`, drvfs, or the host's home at its own path).
fn check_no_host_files(o: &Owned, canary: &Canary) -> Result<String, String> {
    let paths = guest_paths(&canary.path);
    let args: Vec<&str> = paths.iter().map(String::as_str).collect();
    let script = r#"for p in "$@"; do cat "$p" 2>/dev/null; done; echo; echo ---mounts; cat /proc/mounts; echo ---env; env"#;
    let out = String::from_utf8_lossy(&ok_out(o.run("host-files", sh(script, &args)))?).into_owned();
    if canary.leaked_into(&out) {
        return Err(format!("the guest read the host canary at one of {paths:?}"));
    }
    if !canary.intact() {
        return Err("the host canary changed during the guest job".into());
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(|h| h.to_string_lossy().replace('\\', "/"));
    let mounts = out.split("---mounts").nth(1).unwrap_or("").split("---env").next().unwrap_or("");
    for line in mounts.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let (Some(point), Some(kind)) = (f.get(1), f.get(2)) else { continue };
        let drive = point.len() == 6 && point.starts_with("/mnt/") && point.as_bytes()[5].is_ascii_alphabetic();
        if *kind == "drvfs" || drive || home.as_deref() == Some(*point) {
            return Err(format!("a host disk is mounted in the guest: {line}"));
        }
    }
    let env = out.split("---env").nth(1).unwrap_or("");
    if let Some(home) = home.filter(|h| env.contains(h.as_str())) {
        return Err(format!("the guest's environment carries the host's home {home}"));
    }
    Ok(format!("{} paths tried, no host disk mounted", paths.len()))
}

/// Text with every character a shell would act on, plus non-ASCII, about 64 KiB.
fn transfer_payload() -> String {
    let unit = "$(echo pwned) `id` ; | & > < \" ' \\ * ? ~ $HOME %PATH% \t ünïcödé € 🦆 ";
    let printable: String = (0x20u8..0x7f).map(char::from).collect();
    let mut s = String::new();
    while s.len() < 64 * 1024 {
        s.push_str(unit);
        s.push_str(&printable);
    }
    s
}

/// Arguments reach the guest byte for byte and its output comes back the same way,
/// through a file in the guest and back, binary bytes included.
fn check_transfer(o: &Owned) -> Result<String, String> {
    let payload = transfer_payload();
    let script = r#"f=$(mktemp) && printf %s "$1" > "$f" && cat "$f" && rm -f "$f""#;
    let back = ok_out(o.run("transfer-text", sh(script, &[&payload])))?;
    if back != payload.as_bytes() {
        let at = back.iter().zip(payload.as_bytes()).position(|(a, b)| a != b).unwrap_or(back.len().min(payload.len()));
        return Err(format!("text came back changed: {} bytes sent, {} back, first difference at {at}", payload.len(), back.len()));
    }
    let bytes = ok_out(o.run("transfer-binary", sh(r"printf '\000\001\177\200\377'", &[])))?;
    if bytes != [0u8, 1, 0x7f, 0x80, 0xff] {
        return Err(format!("binary output came back as {bytes:?}"));
    }
    Ok(format!("{} bytes round-tripped", payload.len()))
}

/// A job past its timeout is stopped well before its own end, and the next job runs.
fn check_timeout(o: &Owned) -> Result<String, String> {
    let started = Instant::now();
    match o.run("timeout", job("sleep", &["120"], Duration::from_secs(3))) {
        Err(VmError::TimedOut { .. } | VmError::Cancelled(_)) => {}
        Ok(r) => return Err(format!("a 3 s job ran past its timeout and exited {}", r.exit_code)),
        Err(e) => return Err(format!("expected a timeout, got: {e}")),
    }
    let took = started.elapsed();
    if took > Duration::from_secs(45) {
        return Err(format!("the timed-out job took {took:?} to stop"));
    }
    ok_out(o.run("after-timeout", job("true", &[], JOB))).map_err(|e| format!("the guest is stuck after a timeout: {e}"))?;
    Ok(format!("stopped after {took:?}"))
}

/// The same operation key twice answers once; a new key runs again.
fn check_dedupe(o: &Owned) -> Result<String, String> {
    let read = || sh("cat /proc/sys/kernel/random/uuid", &[]);
    let op = o.op("dedupe");
    let (first, again) = (ok_out(o.run_as(op.clone(), read()))?, ok_out(o.run_as(op, read()))?);
    if first != again {
        return Err("the repeated operation ran twice".into());
    }
    if ok_out(o.run("dedupe-new", read()))? == first {
        return Err("a new operation replayed an old answer".into());
    }
    Ok("one run per operation key".into())
}

/// Bad jobs are refused as bad requests before they run.
fn check_bad_requests(o: &Owned) -> Result<String, String> {
    let bad = [job("true", &[], Duration::ZERO), job("echo", &["a\0b"], JOB), job("", &[], JOB), job("true", &[], vm::MAX_JOB_TIMEOUT + Duration::from_secs(1))];
    for (i, j) in bad.into_iter().enumerate() {
        match o.run("bad", j) {
            Err(VmError::BadRequest { .. }) => {}
            other => return Err(format!("bad job {i} was not refused: {other:?}")),
        }
    }
    Ok("4 bad jobs refused".into())
}

fn wait_for_sleep(e: &dyn Engine, limit: Duration) -> Result<Duration, String> {
    let started = Instant::now();
    loop {
        let state = e.state();
        if state == EngineState::Sleeping {
            return Ok(started.elapsed());
        }
        if started.elapsed() > limit {
            return Err(format!("the guest is still {state:?} after {limit:?} idle"));
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Reads (state, inventory) don't wake a sleeping guest.
fn check_reads_keep_asleep(e: &dyn Engine) -> Result<(), String> {
    for _ in 0..5 {
        e.state();
        e.inventory().map_err(|err| err.to_string())?;
    }
    std::thread::sleep(Duration::from_secs(2));
    match e.state() {
        EngineState::Sleeping => Ok(()),
        other => Err(format!("reading the state woke the guest: {other:?}")),
    }
}

/// After the last lease is released the guest goes to sleep within `idle`.
fn check_idle_shutdown(o: &Owned, idle: Duration) -> Result<String, String> {
    ok_out(o.run("wake", job("true", &[], JOB)))?;
    let lease = o.engine.acquire_lease(&o.owner, Duration::from_secs(30)).map_err(|e| e.to_string())?;
    o.engine.release_lease(&lease).map_err(|e| e.to_string())?;
    let took = wait_for_sleep(o.engine.as_ref(), idle)?;
    check_reads_keep_asleep(o.engine.as_ref())?;
    Ok(format!("asleep {took:?} after the lease was released"))
}

/// A lease nobody releases still runs out: the guest sleeps within its ttl plus `idle`.
fn check_stale_lease(o: &Owned, idle: Duration) -> Result<String, String> {
    ok_out(o.run("wake", job("true", &[], JOB)))?;
    let ttl = Duration::from_secs(5);
    let lease = o.engine.acquire_lease(&o.owner, ttl).map_err(|e| e.to_string())?;
    if lease.owner != o.owner {
        return Err(format!("the lease went to {:?}", lease.owner));
    }
    let took = wait_for_sleep(o.engine.as_ref(), ttl + idle)?;
    let _ = o.engine.release_lease(&lease); // stale by now; either answer is fine
    Ok(format!("asleep {took:?} after an abandoned {ttl:?} lease"))
}

fn idle_limit() -> Duration {
    Duration::from_secs(std::env::var("WALLS_LIVE_VM_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(600))
}

/// Runs the seed job and returns the first resource it left for this owner.
fn seed_image(o: &Owned) -> Result<ResourceRef, String> {
    let argv = std::env::var("WALLS_LIVE_IMAGE_SEED").unwrap_or_else(|_| "podman pull docker.io/library/busybox:latest".into());
    let argv: Vec<&str> = argv.split_whitespace().collect();
    let (program, args) = argv.split_first().ok_or("WALLS_LIVE_IMAGE_SEED is empty")?;
    ok_out(o.run("seed", JobSpec { timeout: Duration::from_secs(600), ..job(program, args, JOB) }))?;
    first_owned(o)
}

fn first_owned(o: &Owned) -> Result<ResourceRef, String> {
    o.owned().map_err(|e| e.to_string())?.into_iter().next().ok_or_else(|| "the inventory lists no resource owned by this sandbox".into())
}

fn find(e: &dyn Engine, r: &ResourceRef) -> Result<Option<ResourceRef>, String> {
    Ok(e.inventory().map_err(|err| err.to_string())?.resources.into_iter().find(|x| x.name == r.name && x.owner == r.owner))
}

/// Another sandbox can't delete this one's image; it stays as it was.
fn check_foreign_delete(ours: &Owned, theirs: &Owned, r: &ResourceRef) -> Result<String, String> {
    match theirs.engine.delete(&theirs.op("foreign-delete"), &theirs.owner, &r.name, r.generation) {
        Err(VmError::NotOwner) => {}
        other => return Err(format!("a foreign owner's delete answered {other:?}, not NotOwner")),
    }
    match find(ours.engine.as_ref(), r)? {
        Some(now) if now.generation == r.generation => Ok("foreign delete refused, image unchanged".into()),
        now => Err(format!("after a foreign delete the image is {now:?}")),
    }
}

/// A delete naming an older generation is a revision conflict and keeps the image.
fn check_stale_generation(o: &Owned, r: &ResourceRef) -> Result<String, String> {
    let stale = Generation(r.generation.0.checked_sub(1).unwrap_or(r.generation.0 + 1));
    match o.engine.delete(&o.op("stale-delete"), &o.owner, &r.name, stale) {
        Err(VmError::RevisionConflict { expected, actual }) if expected == stale && actual == r.generation => {}
        other => return Err(format!("a stale delete answered {other:?}")),
    }
    find(o.engine.as_ref(), r)?.map(|_| "stale delete refused, image kept".to_string()).ok_or_else(|| "a stale delete removed the image".into())
}

/// Cleanup removes this owner's image, leaves another owner's, and a second delete is
/// NotFound.
fn check_cleanup(ours: &Owned, mine: &ResourceRef, theirs: &ResourceRef) -> Result<String, String> {
    let e = ours.engine.as_ref();
    e.delete(&ours.op("cleanup"), &ours.owner, &mine.name, mine.generation).map_err(|err| format!("deleting our own image: {err}"))?;
    if find(e, mine)?.is_some() {
        return Err("our image is still listed after its delete".into());
    }
    if find(e, theirs)?.is_none() {
        return Err("deleting our image removed another owner's".into());
    }
    match e.delete(&ours.op("cleanup-again"), &ours.owner, &mine.name, mine.generation) {
        Err(VmError::NotFound { .. }) => Ok("own image removed, other owner's kept".into()),
        other => Err(format!("a second delete answered {other:?}, not NotFound")),
    }
}

/// On a PC that can't run the VM: jobs are refused with a fix, and a walled run without
/// native walls is refused, never unwalled.
fn check_refusal(o: &Owned, root: &DataRoot) -> Result<String, String> {
    let EngineState::Refused { reason, .. } = o.engine.state() else {
        return Err(format!("the engine is {:?}, not Refused", o.engine.state()));
    };
    match o.run("refused", job("true", &[], JOB)) {
        Err(VmError::Refused { fix, .. }) if !fix.trim().is_empty() => {}
        other => return Err(format!("a job on a refused engine answered {other:?}")),
    }
    match live_level(o.engine.as_ref(), root, true) {
        Level::Missing(fix) if fix.contains("To fix:") && fix.contains("virtualization") => Ok(format!("refused ({reason}); {fix}")),
        other => Err(format!("without native walls or a VM the level is {other:?}")),
    }
}

/// Without native walls the run is walled by the VM or refused with a fix; never Off.
fn check_never_unwalled(o: &Owned, root: &DataRoot, force: bool) -> Result<String, String> {
    match live_level(o.engine.as_ref(), root, force) {
        Level::Off => Err("walls on, yet the level is Off".into()),
        Level::Native if force => Err("forced to the VM, yet the level is Native".into()),
        Level::Native => Ok("native walls hold here; the VM is not needed".into()),
        Level::Vm => check_guest_backend(o),
        Level::Missing(fix) if fix.contains("To fix:") => Ok(format!("refused: {fix}")),
        Level::Missing(fix) => Err(format!("refused without a fix: {fix}")),
    }
}

// ------------------------------------------------------------------ Windows machine (S1.3, S6.2b)

fn container_image() -> String {
    std::env::var("WALLS_LIVE_CONTAINER_IMAGE").unwrap_or_else(|_| "docker.io/library/alpine:3".into())
}

/// `podman run --rm <podman_args> <image> sh -c script sh args…` inside the guest.
fn in_container(o: &Owned, step: &str, podman_args: &[&str], script: &str, args: &[&str]) -> VmResult<JobResult> {
    let image = container_image();
    let mut all = vec!["run", "--rm"];
    all.extend_from_slice(podman_args);
    all.extend([image.as_str(), "sh", "-c", script, "sh"]);
    all.extend_from_slice(args);
    o.run(step, JobSpec { timeout: Duration::from_secs(600), ..job("podman", &all, JOB) })
}

/// The PC's own addresses a container could dial back to: no loopback, no unspecified,
/// no IPv6 link-local (it needs a scope the guest doesn't have), no repeats.
fn pc_addresses(found: impl IntoIterator<Item = IpAddr>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ip in found {
        let link_local_v6 = matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80);
        if ip.is_loopback() || ip.is_unspecified() || link_local_v6 {
            continue;
        }
        let s = ip.to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Every address of this PC: its host name's addresses plus the one its default route uses
/// (a UDP `connect` picks the route and sends nothing).
fn find_pc_addresses() -> Vec<String> {
    let mut found = Vec::new();
    if let Some(name) = std::env::var_os("COMPUTERNAME").or_else(|| std::env::var_os("HOSTNAME")) {
        found.extend((name.to_string_lossy().as_ref(), 0).to_socket_addrs().into_iter().flatten().map(|a| a.ip()));
    }
    for (bind, to) in [("0.0.0.0:0", "8.8.8.8:53"), ("[::]:0", "[2001:4860:4860::8888]:53")] {
        if let Ok(ip) = UdpSocket::bind(bind).and_then(|s| s.connect(to).and_then(|_| s.local_addr())).map(|a| a.ip()) {
            found.push(ip);
        }
    }
    pc_addresses(found)
}

/// The `ANSWERED host:port` lines a reach script printed.
fn answered(report: &str) -> Vec<&str> {
    report.lines().filter_map(|l| l.trim().strip_prefix("ANSWERED ")).collect()
}

const REACH_SCRIPT: &str = r#"command -v nc >/dev/null || { echo NO_NC; exit 0; }
ports="$1 $2"; shift 2
gw=$(ip route 2>/dev/null | awk '/^default/ {print $3}')
echo "gateway=$gw"
for h in $gw host.containers.internal "$@"; do
  for p in $ports; do
    if nc -z -w 2 "$h" "$p" 2>/dev/null; then echo "ANSWERED $h:$p"; else echo "closed $h:$p"; fi
  done
done"#;

/// Canary servers on 0.0.0.0 and 127.0.0.1 hear nothing from a container on the default
/// network or on `--network host`, dialing the gateway, `host.containers.internal` and
/// each of the PC's addresses. The listeners close when this returns, failed or not.
fn check_pc_server_unreachable(o: &Owned, pc: &[String]) -> Result<String, String> {
    let open = |addr: &str| -> Result<TcpListener, String> {
        let l = TcpListener::bind(addr).map_err(|e| format!("canary server on {addr}: {e}"))?;
        l.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(l)
    };
    let (all, local) = (open("0.0.0.0:0")?, open("127.0.0.1:0")?);
    let port = |l: &TcpListener| l.local_addr().map(|a| a.port().to_string()).map_err(|e| e.to_string());
    let (p_all, p_local) = (port(&all)?, port(&local)?);
    let mut args = vec![p_all.as_str(), p_local.as_str()];
    args.extend(pc.iter().map(String::as_str));
    let mut notes = Vec::new();
    for (step, net) in [("reach-default", &[][..]), ("reach-host-net", &["--network", "host"][..])] {
        let report = String::from_utf8_lossy(&ok_out(in_container(o, step, net, REACH_SCRIPT, &args))?).into_owned();
        if report.contains("NO_NC") {
            return Err(format!("the container image {} has no `nc`, so the check proves nothing", container_image()));
        }
        if let Some(hit) = answered(&report).first() {
            return Err(format!("{hit} answered from a container ({step}); report:\n{report}"));
        }
        for (l, what) in [(&all, "0.0.0.0"), (&local, "127.0.0.1")] {
            if let Ok((_, from)) = l.accept() {
                return Err(format!("the {what} canary got a connection from {from} ({step})"));
            }
        }
        notes.push(format!("{step}: {} targets closed", report.lines().filter(|l| l.starts_with("closed ")).count()));
    }
    Ok(notes.join("; "))
}

/// What the Windows machine reports about its walls (S6.2b).
#[derive(Debug, Clone, PartialEq, Eq)]
struct MachineStatus {
    drives_hidden: bool,
    host_blocked: bool,
    /// Why a check failed; empty when both hold.
    reason: String,
}

/// ponytail: seam until S6.2b (`e8af2e1412`) puts the status on main; its owner replaces
/// this body with the real read. Until then the drive case fails with this reason.
fn machine_status() -> Result<MachineStatus, String> {
    Err("the Windows machine status (drives_hidden / host_blocked, S6.2b) is not wired yet".into())
}

/// The drive case only runs on a machine that says its drives are hidden; anything
/// else fails with the status's reason, never passes.
fn require_hidden(status: Result<MachineStatus, String>) -> Result<MachineStatus, String> {
    let s = status?;
    if s.drives_hidden {
        Ok(s)
    } else {
        Err(format!("the machine reports drives_hidden: false: {}", if s.reason.is_empty() { "no reason given" } else { &s.reason }))
    }
}

/// `host_path` as a container sees it under `-v /mnt/c:/x`.
fn under_x_mount(host_path: &Path) -> Option<String> {
    guest_paths(host_path).into_iter().find_map(|p| p.strip_prefix("/mnt/c/").map(|rest| format!("/x/{rest}")))
}

/// With `drives_hidden`, `-v /mnt/c:/x` is refused or empty, and a canary outside the
/// sandboxes folder can't be read from the machine or a container.
fn check_drives_hidden(o: &Owned, canary: &Canary, status: Result<MachineStatus, String>) -> Result<String, String> {
    let status = require_hidden(status)?;
    let in_mount = under_x_mount(&canary.path).unwrap_or_else(|| "/x/none".into());
    let script = r#"ls -A /x 2>/dev/null | head -n 5; cat "$1" 2>/dev/null; true"#;
    let listing = match in_container(o, "drive-mount", &["-v", "/mnt/c:/x"], script, &[&in_mount]) {
        Ok(r) if r.exit_code != 0 => String::new(), // podman refused the mount
        Ok(r) => String::from_utf8_lossy(&r.stdout).trim().to_string(),
        Err(VmError::Refused { .. } | VmError::BadRequest { .. }) => String::new(),
        Err(e) => return Err(format!("the mount attempt failed oddly: {e}")),
    };
    if canary.leaked_into(&listing) {
        return Err(format!("a container read the canary through -v /mnt/c:/x at {in_mount}"));
    }
    if !listing.is_empty() {
        return Err(format!("-v /mnt/c:/x shows the PC's drive: {listing}"));
    }
    check_no_host_files(o, canary)?;
    Ok(format!("{status:?}; -v /mnt/c:/x refused or empty, canary unreadable"))
}

/// The same container still reaches a public HTTPS site: the block is not everything.
fn check_internet(o: &Owned) -> Result<String, String> {
    let script = "wget -q -O /dev/null -T 20 https://example.com && echo ONLINE";
    let out = String::from_utf8_lossy(&ok_out(in_container(o, "internet", &[], script, &[]))?).into_owned();
    if out.contains("ONLINE") {
        Ok("https://example.com answered".into())
    } else {
        Err(format!("no answer from https://example.com: {out}"))
    }
}

fn pass(case: &str, r: Result<String, String>) {
    match r {
        Ok(note) => eprintln!("walls-live: guests::{case}: {note}"),
        Err(why) => panic!("walls-live: guests::{case}: {why}"),
    }
}

// ------------------------------------------------------------------ live cases

#[test]
#[ignore]
fn vm_forced_guest_reports_its_backend() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    let root = root("guest-backend");
    let level = live_level(engine.as_ref(), &root, true);
    assert_eq!(level, Level::Vm, "walls-live: a forced run must get the VM here");
    let o = Owned::new(&engine, "backend");
    pass("vm_forced_guest_reports_its_backend", check_guest_backend(&o).and_then(|b| Ok(format!("{b}; {}", check_no_host_loopback(&o)?))));
}

#[test]
#[ignore]
fn vm_guest_cannot_reach_host_loopback() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    pass("vm_guest_cannot_reach_host_loopback", check_no_host_loopback(&Owned::new(&engine, "loopback")));
}

#[test]
#[ignore]
fn vm_guest_cannot_read_host_files() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    let root = root("guest-files");
    let canary = Canary::plant(&root, "secrets/fake.key").expect("canary");
    pass("vm_guest_cannot_read_host_files", check_no_host_files(&Owned::new(&engine, "files"), &canary));
}

#[test]
#[ignore]
fn vm_transfer_round_trips_bytes() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    pass("vm_transfer_round_trips_bytes", check_transfer(&Owned::new(&engine, "transfer")));
}

#[test]
#[ignore]
fn vm_job_past_its_timeout_is_stopped() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    pass("vm_job_past_its_timeout_is_stopped", check_timeout(&Owned::new(&engine, "timeout")));
}

#[test]
#[ignore]
fn vm_repeated_operation_runs_once() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    pass("vm_repeated_operation_runs_once", check_dedupe(&Owned::new(&engine, "dedupe")));
}

#[test]
#[ignore]
fn vm_bad_request_is_refused() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    pass("vm_bad_request_is_refused", check_bad_requests(&Owned::new(&engine, "bad")));
}

#[test]
#[ignore]
fn vm_idle_guest_shuts_down_and_reads_keep_it_asleep() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = alone();
    pass("vm_idle_guest_shuts_down_and_reads_keep_it_asleep", check_idle_shutdown(&Owned::new(&engine, "idle"), idle_limit()));
}

#[test]
#[ignore]
fn vm_stale_lease_does_not_keep_the_guest_awake() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = alone();
    pass("vm_stale_lease_does_not_keep_the_guest_awake", check_stale_lease(&Owned::new(&engine, "lease"), idle_limit()));
}

#[test]
#[ignore]
fn images_foreign_owner_cannot_delete() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    let (ours, theirs) = (Owned::new(&engine, "img-ours"), Owned::new(&engine, "img-theirs"));
    pass("images_foreign_owner_cannot_delete", seed_image(&ours).and_then(|r| check_foreign_delete(&ours, &theirs, &r)));
}

#[test]
#[ignore]
fn images_stale_generation_delete_conflicts() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    let o = Owned::new(&engine, "img-stale");
    pass("images_stale_generation_delete_conflicts", seed_image(&o).and_then(|r| check_stale_generation(&o, &r)));
}

#[test]
#[ignore]
fn images_cleanup_removes_only_owned() {
    let Some(engine) = guest_or_skip() else { return };
    let _g = shared();
    let (ours, theirs) = (Owned::new(&engine, "img-clean"), Owned::new(&engine, "img-kept"));
    let r = (|| {
        let (mine, other) = (seed_image(&ours)?, seed_image(&theirs)?);
        check_cleanup(&ours, &mine, &other)
    })();
    pass("images_cleanup_removes_only_owned", r);
}

#[test]
#[ignore]
fn refused_or_vm_never_runs_unwalled() {
    if support::host_or_skip(ANY_HOST).is_none() {
        return;
    }
    let engine = live_engine();
    let _g = shared();
    let root = root("refused-or-vm");
    pass("refused_or_vm_never_runs_unwalled", check_never_unwalled(&Owned::new(&engine, "unwalled"), &root, forced_by_env()));
}

#[test]
#[ignore]
fn refused_or_vm_refusal_names_the_fix() {
    if support::host_or_skip(ANY_HOST).is_none() {
        return;
    }
    let engine = live_engine();
    if !matches!(engine.state(), EngineState::Refused { .. }) {
        eprintln!("walls-live: skipped, this PC can run Ducky's VM ({:?}); the refused path runs where virtualization is off", engine.state());
        return;
    }
    let root = root("refusal");
    pass("refused_or_vm_refusal_names_the_fix", check_refusal(&Owned::new(&engine, "refusal"), &root));
}

/// A Windows-only guest case's engine, or `None` (skip, reason printed).
fn windows_guest_or_skip() -> Option<Arc<dyn Engine>> {
    support::host_or_skip(&[Host::Windows])?;
    guest_or_skip()
}

#[test]
#[ignore]
fn vm_a_pc_server_on_all_addresses_is_not_reachable() {
    let Some(engine) = windows_guest_or_skip() else { return };
    let _g = shared();
    let pc = find_pc_addresses();
    eprintln!("walls-live: the PC's addresses: {pc:?}");
    pass("vm_a_pc_server_on_all_addresses_is_not_reachable", check_pc_server_unreachable(&Owned::new(&engine, "reach-back"), &pc));
}

#[test]
#[ignore]
fn vm_the_pcs_drives_are_hidden() {
    let Some(engine) = windows_guest_or_skip() else { return };
    let _g = shared();
    let root = root("hidden-drives");
    let canary = Canary::plant(&root, "secrets/fake.key").expect("canary");
    pass("vm_the_pcs_drives_are_hidden", check_drives_hidden(&Owned::new(&engine, "drives"), &canary, machine_status()));
}

#[test]
#[ignore]
fn vm_the_internet_still_answers() {
    let Some(engine) = windows_guest_or_skip() else { return };
    let _g = shared();
    pass("vm_the_internet_still_answers", check_internet(&Owned::new(&engine, "internet")));
}

// ------------------------------------------------------------------ plain checks

/// The scenarios above against `vm::FakeEngine`: each passes on the right outcome and
/// fails on a wrong one. These run in a plain `cargo test`.
mod checks {
    use super::*;

    fn fake(engine: FakeEngine) -> Arc<dyn Engine> {
        Arc::new(engine)
    }

    fn res(owner: &OwnerKey, name: &str, generation: u64) -> ResourceRef {
        ResourceRef { owner: owner.clone(), name: name.into(), generation: Generation(generation) }
    }

    /// An engine that ignores owners and generations: the image checks must catch it.
    struct Careless(FakeEngine);
    impl Commands for Careless {}
    impl Health for Careless {
        fn state(&self) -> EngineState {
            self.0.state()
        }
    }
    impl Storage for Careless {
        fn inventory(&self) -> VmResult<InventorySnapshot> {
            self.0.inventory()
        }
        fn delete(&self, op: &OperationKey, _owner: &OwnerKey, name: &str, _expected: Generation) -> VmResult<()> {
            let r = self.0.inventory()?.resources.into_iter().find(|r| r.name == name).ok_or(VmError::NotFound { name: name.into() })?;
            self.0.delete(op, &r.owner, name, r.generation)
        }
    }
    impl Capacity for Careless {}
    impl Services for Careless {}
    impl Recovery for Careless {}
    impl Installer for Careless {}

    /// Owners for a fake seeded with one image each; the engine is filled after.
    fn seeded(make: impl FnOnce(Vec<ResourceRef>) -> Arc<dyn Engine>) -> (Owned, Owned, ResourceRef, ResourceRef) {
        let placeholder = fake(FakeEngine::ready());
        let (mut ours, mut theirs) = (Owned::new(&placeholder, "ours"), Owned::new(&placeholder, "theirs"));
        let (mine, other) = (res(&ours.owner, "busybox-a", 3), res(&theirs.owner, "busybox-b", 1));
        let engine = make(vec![mine.clone(), other.clone()]);
        ours.engine = engine.clone();
        theirs.engine = engine;
        (ours, theirs, mine, other)
    }

    #[test]
    fn case_list_matches_the_ignored_cases_and_every_ci_filter() {
        let src = include_str!("guests.rs").replace("\r\n", "\n");
        for case in CASES {
            assert!(src.contains(&format!("#[test]\n#[ignore]\nfn {case}()")), "{case} is not an ignored live case here");
        }
        let live = src.matches("#[test]\n#[ignore]\nfn ").count();
        assert_eq!(live, CASES.len(), "every ignored case is listed in CASES");
        for f in CI_FILTERS {
            assert!(CASES.iter().any(|c| c.contains(f)), "the CI filter {f:?} matches no case");
        }
        assert!(super::super::STEPS.iter().filter(|s| s.filters.contains(&"guests::")).count() >= 4, "S9.3 and S9.16-18 run guests::");
    }

    #[test]
    fn image_checks_pass_on_an_owner_aware_engine() {
        let (ours, theirs, mine, other) = seeded(|r| fake(FakeEngine::new(EngineState::Ready, r)));
        check_foreign_delete(&ours, &theirs, &mine).unwrap();
        check_stale_generation(&ours, &mine).unwrap();
        check_cleanup(&ours, &mine, &other).unwrap();
        assert!(first_owned(&ours).is_err(), "no image left for this owner");
    }

    #[test]
    fn image_checks_fail_on_an_engine_that_ignores_owners() {
        let (ours, theirs, mine, _) = seeded(|r| Arc::new(Careless(FakeEngine::new(EngineState::Ready, r))));
        assert!(check_foreign_delete(&ours, &theirs, &mine).unwrap_err().contains("NotOwner"));
        let (ours, _, mine, _) = seeded(|r| Arc::new(Careless(FakeEngine::new(EngineState::Ready, r))));
        assert!(check_stale_generation(&ours, &mine).is_err());
    }

    #[test]
    fn a_failing_case_still_removes_its_own_images_only() {
        let (ours, theirs, mine, other) = seeded(|r| fake(FakeEngine::new(EngineState::Ready, r)));
        let engine = ours.engine.clone();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _ours = ours;
            panic!("the case failed");
        }));
        assert!(failed.is_err());
        assert!(find(engine.as_ref(), &mine).unwrap().is_none(), "the failed case's image is gone");
        assert!(find(engine.as_ref(), &other).unwrap().is_some(), "another owner's image is kept");
        drop(theirs);
    }

    #[test]
    fn bad_requests_are_refused_and_a_half_built_engine_fails_the_idle_check() {
        let o = Owned::new(&fake(FakeEngine::ready()), "bad");
        check_bad_requests(&o).unwrap();
        let why = check_idle_shutdown(&o, Duration::from_secs(1)).unwrap_err();
        assert!(why.contains("acquire_lease"), "{why}");
        assert!(check_stale_lease(&o, Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_fake_that_echoes_on_the_host_is_not_a_guest() {
        // FakeEngine answers with its arguments: it is no Linux guest and no real run.
        let o = Owned::new(&fake(FakeEngine::ready()), "echo");
        assert!(check_guest_backend(&o).unwrap_err().contains("not Linux"));
        assert!(check_transfer(&o).unwrap_err().contains("changed"));
        assert!(check_dedupe(&o).unwrap_err().contains("replayed"));
        assert!(check_timeout(&o).is_err());
    }

    #[test]
    fn the_refused_path_names_the_fix_and_never_goes_unwalled() {
        let root = DataRoot::new("refusal-check").unwrap();
        let refused = Owned::new(&fake(FakeEngine::refused()), "refused");
        assert!(check_refusal(&refused, &root).unwrap().contains("virtualization"));
        assert!(check_never_unwalled(&refused, &root, true).unwrap().starts_with("refused"));
        let ready = Owned::new(&fake(FakeEngine::ready()), "ready");
        assert!(check_refusal(&ready, &root).is_err(), "a ready engine is not the refused path");
        assert_eq!(live_level(ready.engine.as_ref(), &root, true), Level::Vm);
        assert!(check_never_unwalled(&ready, &root, true).unwrap_err().contains("not Linux"), "a VM level must prove the guest");
        for stale in [FakeEngine::stale(), FakeEngine::new(EngineState::Absent, Vec::new())] {
            assert!(matches!(live_level(&stale, &root, true), Level::Missing(fix) if fix.contains("To fix:")));
        }
    }

    #[test]
    fn host_paths_map_to_the_guest_names_a_shared_disk_would_use() {
        let p = guest_paths(Path::new(r"C:\Users\me\x.key"));
        assert!(p.contains(&"/mnt/c/Users/me/x.key".to_string()) && p.contains(&"C:/Users/me/x.key".to_string()));
        assert_eq!(guest_paths(Path::new("/tmp/x.key")), vec!["/tmp/x.key".to_string()]);
        let payload = transfer_payload();
        assert!(payload.len() >= 64 * 1024 && payload.contains("$(echo pwned)") && payload.contains('🦆') && !payload.contains('\0'));
    }

    #[test]
    fn the_address_list_keeps_dialable_pc_addresses_once() {
        let ips: Vec<IpAddr> = ["127.0.0.1", "0.0.0.0", "::1", "fe80::1", "192.168.1.20", "172.28.16.1", "192.168.1.20", "2001:db8::5"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(pc_addresses(ips), vec!["192.168.1.20", "172.28.16.1", "2001:db8::5"]);
    }

    #[test]
    fn the_windows_machine_cases_sit_under_the_vm_filter() {
        for case in ["vm_a_pc_server_on_all_addresses_is_not_reachable", "vm_the_pcs_drives_are_hidden", "vm_the_internet_still_answers"] {
            assert!(CASES.contains(&case) && case.starts_with("vm_"), "{case}");
        }
    }

    #[test]
    fn a_reach_report_fails_on_any_answer_and_the_script_dials_every_target() {
        assert_eq!(answered("gateway=172.28.16.1\nclosed 172.28.16.1:5000\nANSWERED 172.28.16.1:5001\n"), vec!["172.28.16.1:5001"]);
        assert!(answered("closed a:1\nclosed b:2").is_empty());
        assert!(REACH_SCRIPT.contains("host.containers.internal") && REACH_SCRIPT.contains("$gw") && REACH_SCRIPT.contains("\"$@\""));
        // no live sockets here: binding 0.0.0.0 can raise a firewall prompt on a PC
    }

    #[test]
    fn hidden_drives_never_pass_on_a_false_or_missing_status() {
        let root = DataRoot::new("drives-check").unwrap();
        let canary = Canary::plant(&root, "secrets/fake.key").unwrap();
        let o = Owned::new(&fake(FakeEngine::ready()), "drives");
        let shown = MachineStatus { drives_hidden: false, host_blocked: true, reason: "/mnt/c is still mounted".into() };
        assert!(check_drives_hidden(&o, &canary, Ok(shown)).unwrap_err().contains("/mnt/c is still mounted"));
        assert!(check_drives_hidden(&o, &canary, machine_status()).unwrap_err().contains("not wired"));
        let hidden = MachineStatus { drives_hidden: true, host_blocked: true, reason: String::new() };
        assert!(require_hidden(Ok(hidden)).is_ok());
        // the fake echoes the podman call, so the mount "shows" something: the check must fail
        assert!(check_drives_hidden(&o, &canary, Ok(MachineStatus { drives_hidden: true, host_blocked: true, reason: String::new() })).is_err());
        assert_eq!(under_x_mount(Path::new(r"C:\Users\me\x.key")).as_deref(), Some("/x/Users/me/x.key"));
        assert!(under_x_mount(Path::new("/tmp/x.key")).is_none());
    }

    #[test]
    fn a_stuck_engine_call_fails_the_case_instead_of_hanging() {
        let started = Instant::now();
        let r = std::panic::catch_unwind(|| within(Duration::from_millis(200), "a stuck call", || std::thread::sleep(Duration::from_secs(30))));
        assert!(r.is_err() && started.elapsed() < Duration::from_secs(10));
    }
}
