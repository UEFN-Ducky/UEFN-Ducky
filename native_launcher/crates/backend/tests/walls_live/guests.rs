//! Live guest cases: Ducky's Linux VM standing in for native walls, and the images it
//! keeps (S9.3, S9.16, S9.17, S9.18). Every step runs them with the filter `guests::`;
//! the CI jobs also pick them by the substrings `vm`, `images` and `refused_or_vm`
//! (every name in [`CASES`] holds one of them).
//!
//! - Live cases are `#[ignore]`, skip on hosts [`hosts_for`] doesn't list, and drive the
//!   production engine (`vm::production()`). An unset engine fails the case; it never skips.
//!   The two `refused_or_vm_` cases are the exception: on a PC where the VM was never set up
//!   they prove the product's refusal instead ([`check_no_engine`]).
//! - The engine runs `podman` and `service` jobs only, so every guest command runs in a
//!   container: `podman run --rm --name <case's own> <image> …`. The image is S6.9's box
//!   image (`vm::image::ensure_box_image`: bash, curl, git, netcat-openbsd, procps), or
//!   `WALLS_LIVE_CONTAINER_IMAGE`. [`Owned`] removes the case's containers when it ends.
//! - A PC whose engine answers `Refused` (no virtualization) skips the cases that need a
//!   running guest, with the reason, unless `WALLS_LIVE_REQUIRE_VM=1` (required CI jobs)
//!   makes that a failure. `refused_or_vm_refusal_names_the_fix` is the case that runs
//!   exactly there.
//! - `DUCKY_SANDBOX_WALLS=vm` forces the VM in `refused_or_vm_never_runs_unwalled`;
//!   `vm_forced_guest_reports_its_backend` always forces it.
//! - `WALLS_LIVE_VM_IDLE_SECS` (default 600) is how long an idle guest may stay up;
//!   `WALLS_LIVE_IMAGE_SEED` (argv, default `podman pull docker.io/library/busybox:latest`)
//!   is the guest job that leaves an image owned by the case.
//! - The machine's own safety answer ([`machine_status`]): Windows `vm::windows::ensure_ready`,
//!   macOS and Linux `vm::ready` (the same Lima machine), all read back through `vm::status()`
//!   (`drives_hidden`, `host_blocked`, `host_block`).
//! - A call the product doesn't make yet fails its case naming the call; it never skips
//!   and never passes.
//! - Binding the 0.0.0.0 canary may raise a firewall prompt on a PC that never ran this
//!   test binary; the case prints that first and never changes a firewall setting.
//! - `WALLS_LIVE_SETUP_VM=1` lets `setup_vm_on_a_fresh_machine` set Ducky's Linux VM up as the
//!   Sandbox tab's click does (`sandbox_vm_start`: `vm::vm().set_up_blocking()`, the sandbox image too). A fresh CI
//!   machine runs it first; without the variable it prints a skip and touches nothing.
//! - `WALLS_LIVE_SLOW_VM=1` (a Linux machine without KVM): `turn_on_the_slow_vm` turns the slow VM
//!   on as the person does, and the set-up then makes that one, with six times the patience.
//! - Each case has its own `OwnerKey` and `DataRoot`; [`Owned`] removes only that owner's
//!   resources and containers when the case ends, passed or failed.
//!
//! The scenario bodies take the engine as a parameter, so the plain checks at the bottom
//! run them against `vm::FakeEngine` and prove each one fails on a wrong outcome.

use super::support::{self, Canary, DataRoot, Host, ANY_HOST};
use backend::sandbox::vm::image::{ensure_box_image, BoxImage};
use backend::sandbox::vm::{self, *};
use backend::sandbox::walls::{self, Level, Os, Probe, VmReq};
use serde_json::Value;
use std::net::{IpAddr, TcpListener, ToSocketAddrs, UdpSocket};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Every live case, for the harness's filter check (kept honest by `checks::case_list_*`).
pub const CASES: &[&str] = &[
    "turn_on_the_slow_vm",
    "setup_vm_on_a_fresh_machine",
    "vm_forced_guest_reports_its_backend",
    "vm_guest_cannot_reach_host_loopback",
    "vm_guest_cannot_read_host_files",
    "vm_transfer_round_trips_bytes",
    "vm_job_past_its_timeout_is_stopped",
    "vm_repeated_operation_runs_once",
    "vm_bad_request_is_refused",
    "vm_idle_guest_shuts_down_and_reads_keep_it_asleep",
    "vm_stale_lease_does_not_keep_the_guest_awake",
    "vm_started_by_something_else_stays_on",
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

/// Where a case runs: the drive check is about WSL's `/mnt/<drive>`, so Windows only;
/// and only Windows ends a distro nothing holds. Everything else runs on every OS that runs
/// containers.
pub fn hosts_for(case: &str) -> &'static [Host] {
    match case {
        "vm_the_pcs_drives_are_hidden" | "vm_started_by_something_else_stays_on" => &[Host::Windows],
        _ => ANY_HOST,
    }
}

const JOB: Duration = Duration::from_secs(120);
/// Extra time over a job's own timeout before the case gives up on the engine call.
const CALL_GRACE: Duration = Duration::from_secs(60);
/// How long a first box-image build may take (S6.9 builds it inside the VM).
const IMAGE_BUILD: Duration = Duration::from_secs(15 * 60);

// ------------------------------------------------------------------ fixtures

/// The set-up VM, for every case in this binary that uses it: cases whose subject is the VM's
/// own lifecycle (an idle stop, a killed backend's VM, a lease) take it for writing and run
/// alone; every other case on that VM (`guests::`, `services::` fixtures, `caps::` container
/// cases, `tools::` cases on the shared data folder) shares it. A case running beside an idle
/// case kept the VM up, so its idle stop never came (CI round 13, vm-fallback-x64).
/// ponytail: in-process only; other test binaries using the VM at the same time can
/// still keep it awake, so the final test runs the idle cases' step on its own.
static GUEST: RwLock<()> = RwLock::new(());

pub(crate) fn shared() -> RwLockReadGuard<'static, ()> {
    GUEST.read().unwrap_or_else(|p| p.into_inner())
}
pub(crate) fn alone() -> RwLockWriteGuard<'static, ()> {
    GUEST.write().unwrap_or_else(|p| p.into_inner())
}

/// How long a case that judges the VM's own stop waits for other processes to let it go.
const OTHERS_GONE: Duration = Duration::from_secs(10 * 60);

/// [`alone`], and the VM to itself across processes too, for a case that judges whether the
/// VM stops or stays asleep. Since the product never stops a machine another Ducky process
/// holds a share of (`users.lock` in its bring-up folder, `engine::others_use_in`), a share
/// any other process still holds keeps the VM up whatever the case does: a backend or helper
/// a finished case left running, or this test process itself, which keeps the share its
/// earlier `guests::` cases took until its own 10-minute idle stop (vm-fallback-x64 round
/// 50634293016: `review_a_stack_keeps_the_vm_up` judged `down` while a share was held).
/// This process lets go of its own share first (`stop_now`: an idle stop's own first step,
/// which also stops the VM when nobody else uses it; the case wakes it again), then waits up
/// to [`OTHERS_GONE`] for every other share to go. Still held then: the case fails here,
/// naming the lock and what the idle stop sees.
pub(crate) fn vm_to_itself(case: &str) -> RwLockWriteGuard<'static, ()> {
    let only = alone();
    let Some(lock) = users_lock() else { return only };
    if let Some(engine) = backend::sandbox::vm::engine::started() {
        engine.stop_now();
    }
    let started = Instant::now();
    while held_elsewhere(&lock) {
        if started.elapsed() >= OTHERS_GONE {
            panic!(
                "walls-live: {case}: another process still holds a share of the VM ({}) after {OTHERS_GONE:?}, so whether the VM stops cannot be judged: a process a finished case left running, or a case beside this one\nidle stop sees: {}",
                lock.display(),
                backend::sandbox::vm::engine::global().idle_report()
            );
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    if started.elapsed() > Duration::from_secs(5) {
        eprintln!("walls-live: {case}: waited {:?} for other processes to let the VM go", started.elapsed());
    }
    only
}

/// This Ducky's machine's `users.lock`, where it has a machine to stop (none on Linux, whose
/// engine is the PC's own Podman: never stopped, so nothing to judge or wait for).
fn users_lock() -> Option<std::path::PathBuf> {
    let driver = backend::sandbox::vm::engine::PodmanDriver::for_this_ducky();
    if driver.os == backend::sandbox::vm::engine::Os::Linux {
        return None;
    }
    Some(driver.paths.app_data.join("vm").join(format!("bring-up-{}", driver.machine)).join("users.lock"))
}

/// Another handle holds a share of `lock` (another process, or this one's own share: both
/// conflict with an exclusive lock, as in the product's own check). No file: nobody does.
pub(crate) fn held_elsewhere(lock: &Path) -> bool {
    let Ok(probe) = std::fs::OpenOptions::new().read(true).append(true).open(lock) else { return false };
    matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// Who holds the VM, for a failure: what the idle stop sees and whether another process
/// holds a share.
pub(crate) fn vm_holders() -> String {
    let shared = users_lock().map(|lock| format!("{}: {}", lock.display(), if held_elsewhere(&lock) { "a share is held" } else { "no share held" }));
    let idle = backend::sandbox::vm::idle::setting().as_secs();
    format!("idle time: {idle} s\nidle stop sees: {}\nusers.lock: {}", backend::sandbox::vm::engine::global().idle_report(), shared.unwrap_or_else(|| "none (no machine here)".into()))
}

#[test]
fn a_share_another_handle_holds_is_seen_and_goes_with_it() {
    let dir = std::env::temp_dir().join(format!("walls-live-users-lock-{}-{}", std::process::id(), nanos()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock = dir.join("users.lock");
    assert!(!held_elsewhere(&lock), "no file: nobody holds it");
    let user = std::fs::OpenOptions::new().create(true).read(true).append(true).open(&lock).unwrap();
    assert!(!held_elsewhere(&lock), "a file nobody locked is free");
    user.try_lock_shared().unwrap();
    assert!(held_elsewhere(&lock), "a held share is seen");
    drop(user);
    assert!(!held_elsewhere(&lock), "a share goes with its holder");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_vm_lifecycle_case_waits_for_every_case_on_the_vm_and_they_for_it() {
    let one = shared();
    let two = shared();
    assert!(GUEST.try_write().is_err(), "a lifecycle case started beside a case on the VM");
    drop((one, two));
    let only = alone();
    assert!(GUEST.try_read().is_err(), "a case on the VM started beside a lifecycle case");
    drop(only);
}

/// The product's engine, or `None` on a PC where Ducky's Linux VM was never set up.
fn live_engine() -> Option<Arc<dyn Engine>> {
    vm::production().map(Arc::from)
}

/// The engine for `case` when this host runs it and can run a guest, or `None` (skip,
/// reason printed).
fn guest_or_skip(case: &str) -> Option<Arc<dyn Engine>> {
    support::host_or_skip(hosts_for(case))?;
    let Some(engine) = live_engine() else {
        panic!("walls-live: guests::{case} needs a guest, and Ducky's Linux VM is not set up on this PC (vm::production() is None). Set it up in the Sandbox tab; only the refused_or_vm cases run without it");
    };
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

fn job(program: &str, args: &[&str], timeout: Duration) -> JobSpec {
    JobSpec { program: program.into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout }
}

/// The image every case's containers start from: `WALLS_LIVE_CONTAINER_IMAGE`, else S6.9's
/// box image (built in the VM the first time; "setting up" is waited out).
fn resolve_image(engine: &dyn Engine) -> Result<String, String> {
    if let Ok(image) = std::env::var("WALLS_LIVE_CONTAINER_IMAGE") {
        return Ok(image);
    }
    let started = Instant::now();
    loop {
        match ensure_box_image(engine) {
            Ok(BoxImage::Ready(tag)) => return Ok(tag),
            Ok(BoxImage::SettingUp) if started.elapsed() < IMAGE_BUILD => std::thread::sleep(Duration::from_secs(5)),
            Ok(BoxImage::SettingUp) => return Err(format!("vm::image::ensure_box_image still setting up after {IMAGE_BUILD:?}")),
            Err(why) => return Err(format!("vm::image::ensure_box_image: {why}")),
        }
    }
}

/// One case's owner in the engine. Dropping it removes that owner's resources and the
/// containers it started, nothing else.
struct Owned {
    engine: Arc<dyn Engine>,
    owner: OwnerKey,
    step: AtomicU64,
    image: OnceLock<Result<String, String>>,
    containers: Mutex<Vec<String>>,
}

impl Owned {
    fn new(engine: &Arc<dyn Engine>, case: &str) -> Self {
        let owner = OwnerKey::new("walls-live", format!("{case}-{}-{}", std::process::id(), nanos()));
        Self { engine: engine.clone(), owner, step: AtomicU64::new(0), image: OnceLock::new(), containers: Mutex::new(Vec::new()) }
    }
    fn next(&self) -> u64 {
        self.step.fetch_add(1, Ordering::Relaxed)
    }
    fn op(&self, step: &str) -> OperationKey {
        OperationKey(format!("{}/{}/{step}-{}", self.owner.chat, self.owner.sandbox, self.next()))
    }
    fn run_as(&self, op: OperationKey, job: JobSpec) -> VmResult<JobResult> {
        let (engine, owner) = (self.engine.clone(), self.owner.clone());
        let what = format!("guest job `{} {}`", job.program, job.args.join(" ").chars().take(80).collect::<String>());
        // The product makes a job wait for a sleeping VM to wake, outside the job's own timeout.
        within(job.timeout + CALL_GRACE + vm::JOB_WAKE_WAIT, &what, move || engine.run(&op, &owner, &job))
    }
    fn run(&self, step: &str, job: JobSpec) -> VmResult<JobResult> {
        self.run_as(self.op(step), job)
    }
    fn image(&self) -> Result<String, String> {
        self.image.get_or_init(|| resolve_image(self.engine.as_ref())).clone()
    }
    /// `podman run --rm --name <new> <podman_args> <image> <argv>`, remembered for cleanup.
    fn box_job(&self, podman_args: &[&str], argv: &[&str], timeout: Duration) -> VmResult<JobSpec> {
        let image = self.image().map_err(|reason| VmError::Refused { reason, fix: "set up the box image (Sandbox tab)".into() })?;
        let name = format!("walls-live-{}-{}", self.owner.sandbox.replace('_', "-"), self.next());
        self.containers.lock().unwrap_or_else(|p| p.into_inner()).push(name.clone());
        let mut all = vec!["run", "--rm", "--name", name.as_str()];
        all.extend_from_slice(podman_args);
        all.push(image.as_str());
        all.extend_from_slice(argv);
        Ok(job("podman", &all, timeout))
    }
    fn in_box(&self, step: &str, podman_args: &[&str], argv: &[&str], timeout: Duration) -> VmResult<JobResult> {
        let spec = self.box_job(podman_args, argv, timeout)?;
        self.run(step, spec)
    }
    /// `sh -c script sh args…` in a container: the arguments reach the script as `$1…`.
    fn sh(&self, step: &str, podman_args: &[&str], script: &str, args: &[&str]) -> VmResult<JobResult> {
        let mut argv = vec!["sh", "-c", script, "sh"];
        argv.extend_from_slice(args);
        self.in_box(step, podman_args, &argv, JOB)
    }
    fn owned(&self) -> VmResult<Vec<ResourceRef>> {
        Ok(self.engine.inventory()?.resources.into_iter().filter(|r| r.owner == self.owner).collect())
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let names = std::mem::take(&mut *self.containers.lock().unwrap_or_else(|p| p.into_inner()));
        if !names.is_empty() {
            let mut args = vec!["rm", "-f", "--ignore"];
            args.extend(names.iter().map(String::as_str));
            let op = OperationKey(format!("{}/{}/cleanup-containers", self.owner.chat, self.owner.sandbox));
            if let Err(e) = self.engine.run(&op, &self.owner, &job("podman", &args, Duration::from_secs(60))) {
                eprintln!("walls-live: removing this case's containers failed: {e}");
            }
        }
        for r in self.owned().unwrap_or_default() {
            let op = OperationKey(format!("{}/{}/cleanup-{}-{}", self.owner.chat, self.owner.sandbox, r.name, r.generation.0));
            if let Err(e) = self.engine.delete(&op, &self.owner, &r.name, r.generation) {
                eprintln!("walls-live: cleanup of {} failed: {e}", r.name);
            }
        }
    }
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
pub fn vm_req(engine: &dyn Engine) -> VmReq {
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
    level_with(vm_req(engine), root, force)
}

/// [`live_level`] from what the VM fallback can count on.
pub fn level_with(vm: VmReq, root: &DataRoot, force: bool) -> Level {
    let os = Os::host().expect("walls-live: Ducky has walls on this OS");
    let native = if force {
        Err("forced to the VM by DUCKY_SANDBOX_WALLS=vm".to_string())
    } else {
        walls::adapter_for(os).and_then(|a| a.probe(&probe_policy(root)))
    };
    walls::select(true, &Probe { os, native, vm })
}

fn forced_by_env() -> bool {
    std::env::var("DUCKY_SANDBOX_WALLS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("vm"))
}

// ------------------------------------------------------------------ scenarios

/// The job ran in a Linux container in Ducky's VM, not on this PC: `uname -s` is Linux,
/// Podman's `/run/.containerenv` is there, and on a Linux PC the guest's boot id is not the
/// PC's own (a container straight on the PC's kernel would share it).
fn check_guest_backend(o: &Owned) -> Result<String, String> {
    let script = "uname -s; cat /proc/sys/kernel/random/boot_id; test -f /run/.containerenv && echo CONTAINER";
    let out = String::from_utf8_lossy(&ok_out(o.sh("backend", &[], script, &[]))?).into_owned();
    let lines: Vec<&str> = out.lines().map(str::trim).collect();
    let (kernel, boot) = (lines.first().copied().unwrap_or(""), lines.get(1).copied().unwrap_or(""));
    if kernel != "Linux" {
        return Err(format!("guest kernel is {kernel:?}, not Linux: the job did not run in Ducky's VM"));
    }
    if boot.is_empty() {
        return Err("guest has no boot id".into());
    }
    let host_boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    if host_boot.trim() == boot {
        return Err(format!("guest boot id {boot} is this PC's own: the job ran on the PC's kernel, not in Ducky's VM"));
    }
    if !lines.contains(&"CONTAINER") {
        return Err("no /run/.containerenv: the job did not run in a Podman container".into());
    }
    Ok(format!("backend=container kernel={kernel} boot_id={boot}"))
}

/// A listener on the host's loopback sees no connection from the guest, under any of
/// the names VMs use for the host.
fn check_no_host_loopback(o: &Owned) -> Result<String, String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port().to_string();
    let script = r#"command -v nc >/dev/null || { echo NO_NC; exit 0; }
for h in 127.0.0.1 localhost host.lima.internal host.docker.internal host.containers.internal; do
  if nc -z -w 2 "$h" "$1" 2>/dev/null; then echo "open $h"; else echo "closed $h"; fi
done"#;
    let report = String::from_utf8_lossy(&ok_out(o.sh("loopback", &[], script, &[&port]))?).into_owned();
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
    let out = String::from_utf8_lossy(&ok_out(o.sh("host-files", &[], script, &args))?).into_owned();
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
/// At least `at_least` bytes of awkward text.
fn transfer_payload(at_least: usize) -> String {
    let unit = "$(echo pwned) `id` ; | & > < \" ' \\ * ? ~ $HOME %PATH% \t ünïcödé € 🦆 ";
    let printable: String = (0x20u8..0x7f).map(char::from).collect();
    let mut s = String::new();
    while s.len() < at_least {
        s.push_str(unit);
        s.push_str(&printable);
    }
    s
}

/// Arguments reach the guest byte for byte and its output comes back the same way,
/// through a file in the guest and back, binary bytes included.
fn check_transfer(o: &Owned) -> Result<String, String> {
    let script = r#"f=$(mktemp) && printf %s "$1" > "$f" && cat "$f" && rm -f "$f""#;
    // Windows starts the VM's client with one command line of at most 32,767 characters: an
    // argument that cannot fit is refused with that reason before anything starts, and the
    // round trip uses one that fits.
    if cfg!(windows) {
        match o.sh("transfer-too-long", &[], script, &[&transfer_payload(64 * 1024)]) {
            Err(VmError::BadRequest { reason }) if reason.contains("32767") => {}
            other => return Err(format!("a 64 KB argument on Windows was not refused as too long for a command line: {other:?}")),
        }
    }
    let payload = transfer_payload(if cfg!(windows) { 16 * 1024 } else { 64 * 1024 });
    let back = ok_out(o.sh("transfer-text", &[], script, &[&payload]))?;
    if back != payload.as_bytes() {
        let at = back.iter().zip(payload.as_bytes()).position(|(a, b)| a != b).unwrap_or(back.len().min(payload.len()));
        return Err(format!("text came back changed: {} bytes sent, {} back, first difference at {at}", payload.len(), back.len()));
    }
    let bytes = ok_out(o.sh("transfer-binary", &[], r"printf '\000\001\177\200\377'", &[]))?;
    if bytes != [0u8, 1, 0x7f, 0x80, 0xff] {
        return Err(format!("binary output came back as {bytes:?}"));
    }
    Ok(format!("{} bytes round-tripped", payload.len()))
}

/// A job past its timeout is stopped well before its own end, and the next job runs.
fn check_timeout(o: &Owned) -> Result<String, String> {
    // Awake first: a wake (about a minute from asleep) is not part of the job's 3 s.
    let asked = Instant::now();
    ok_out(o.in_box("awake", &[], &["true"], JOB)).map_err(|e| format!("the guest did not run a job before the timeout check: {e}"))?;
    let woke = asked.elapsed();
    let started = Instant::now();
    match o.in_box("timeout", &[], &["sleep", "120"], Duration::from_secs(3)) {
        Err(VmError::TimedOut { .. } | VmError::Cancelled(_)) => {}
        Ok(r) => return Err(format!("a 3 s job ran past its timeout and exited {}", r.exit_code)),
        Err(e) => return Err(format!("expected a timeout, got: {e}")),
    }
    let took = started.elapsed();
    if took > Duration::from_secs(45) {
        return Err(format!("the timed-out job took {took:?} to stop"));
    }
    ok_out(o.in_box("after-timeout", &[], &["true"], JOB)).map_err(|e| format!("the guest is stuck after a timeout: {e}"))?;
    Ok(format!("stopped after {took:?} (the job before it, wake included, took {woke:?})"))
}

/// The same operation key twice answers once; a new key runs again.
fn check_dedupe(o: &Owned) -> Result<String, String> {
    let read = |o: &Owned| o.box_job(&[], &["cat", "/proc/sys/kernel/random/uuid"], JOB);
    let spec = read(o).map_err(|e| e.to_string())?;
    let op = o.op("dedupe");
    let (first, again) = (ok_out(o.run_as(op.clone(), spec.clone()))?, ok_out(o.run_as(op, spec))?);
    if first != again {
        return Err("the repeated operation ran twice".into());
    }
    let fresh = read(o).map_err(|e| e.to_string())?;
    if ok_out(o.run("dedupe-new", fresh))? == first {
        return Err("a new operation replayed an old answer".into());
    }
    Ok("one run per operation key".into())
}

/// Bad jobs are refused as bad requests before they run.
fn check_bad_requests(o: &Owned) -> Result<String, String> {
    let bad = [
        job("podman", &["info"], Duration::ZERO),
        job("podman", &["run", "a\0b"], JOB),
        job("", &[], JOB),
        job("podman", &["info"], vm::MAX_JOB_TIMEOUT + Duration::from_secs(1)),
    ];
    for (i, j) in bad.into_iter().enumerate() {
        match o.run("bad", j) {
            Err(VmError::BadRequest { .. }) => {}
            other => return Err(format!("bad job {i} was not refused: {other:?}")),
        }
    }
    Ok("4 bad jobs refused".into())
}

/// Walled code never runs a program on the VM itself: anything but `podman` and `service`
/// is a bad request.
fn check_only_podman(o: &Owned) -> Result<String, String> {
    for program in ["sh", "rm", "curl"] {
        match o.run("not-podman", job(program, &["-c", "true"], JOB)) {
            Err(VmError::BadRequest { .. }) => {}
            other => return Err(format!("the VM ran {program:?} directly: {other:?}")),
        }
    }
    Ok("only podman and service jobs run".into())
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

/// What the product needs on top of its idle time before the guest reads as asleep: its
/// watch looks every `vm::idle::LOOK_EVERY`, then asks `podman ps` and stops the machine
/// (S1.3 saw a stop take up to a minute). The idle time itself is a floor, never a ceiling.
const STOP_SLACK: Duration = Duration::from_secs(60);

fn sleep_limit(idle: Duration) -> Duration {
    idle + vm::idle::LOOK_EVERY + STOP_SLACK
}

/// After the last lease is released the guest goes to sleep within `idle` (plus [`sleep_limit`]'s room).
fn check_idle_shutdown(o: &Owned, idle: Duration) -> Result<String, String> {
    ok_out(o.in_box("wake", &[], &["true"], JOB))?;
    let lease = o.engine.acquire_lease(&o.owner, Duration::from_secs(30)).map_err(|e| format!("Services::acquire_lease: {e}"))?;
    o.engine.release_lease(&lease).map_err(|e| format!("Services::release_lease: {e}"))?;
    let took = wait_for_sleep(o.engine.as_ref(), sleep_limit(idle))?;
    check_reads_keep_asleep(o.engine.as_ref())?;
    Ok(format!("asleep {took:?} after the lease was released"))
}

/// A lease nobody releases still runs out: the guest sleeps within its ttl plus `idle`.
fn check_stale_lease(o: &Owned, idle: Duration) -> Result<String, String> {
    ok_out(o.in_box("wake", &[], &["true"], JOB))?;
    let ttl = Duration::from_secs(5);
    let lease = o.engine.acquire_lease(&o.owner, ttl).map_err(|e| format!("Services::acquire_lease: {e}"))?;
    if lease.owner != o.owner {
        return Err(format!("the lease went to {:?}", lease.owner));
    }
    let slept = wait_for_sleep(o.engine.as_ref(), ttl + sleep_limit(idle)).map_err(|e| format!("{e}: an abandoned lease must run out (Services::acquire_lease's ttl)"));
    let _ = o.engine.release_lease(&lease); // stale by now, or still held after a failure
    Ok(format!("asleep {:?} after an abandoned {ttl:?} lease", slept?))
}

/// Windows ends a distro about 15 s after the last `wsl.exe` in it when nothing keeps it on.
const LEFT_ALONE: Duration = Duration::from_secs(120);

/// This boot of Ducky's distro: when its first process started, in the shared kernel's boot. All
/// distros share one kernel, so its boot id alone stays the same when only the distro restarts.
/// Over ssh, which never starts a machine that is off.
fn distro_boot() -> Result<String, String> {
    use backend::sandbox::vm::engine;
    let ducky = engine::PodmanDriver::for_this_ducky();
    let args = ["machine", "ssh", ducky.machine.as_str(), "cat", "/proc/sys/kernel/random/boot_id", "/proc/1/stat"];
    let ran = support::run_with_timeout(&mut engine::podman(ducky.os, &ducky.paths, &ducky.machine).command(&args), Duration::from_secs(60)).map_err(|e| e.to_string())?;
    if !ran.ok() {
        return Err(format!("the VM doesn't answer: {}", ran.text()));
    }
    boot_of(&ran.stdout).ok_or_else(|| format!("no boot in: {}", ran.text()))
}

/// `<kernel boot id>/<start time of process 1>` from the two files of [`distro_boot`].
fn boot_of(said: &str) -> Option<String> {
    let id = said.lines().map(str::trim).find(|line| line.len() == 36 && line.matches('-').count() == 4)?;
    // The name in brackets may hold spaces; the start time is field 22, the 20th after it.
    let (_, after) = said.lines().find(|line| line.starts_with("1 ("))?.rsplit_once(')')?;
    Some(format!("{id}/{}", after.split_whitespace().nth(19)?))
}

/// Another program boots the distro, Ducky uses it, and it is still the same boot after
/// [`LEFT_ALONE`].
fn check_started_by_something_else(o: &Owned) -> Result<String, String> {
    use backend::sandbox::vm::engine;
    ok_out(o.in_box("wake", &[], &["true"], JOB))?;
    engine::global().stop_for_person().map_err(|e| format!("the stop: {e}"))?;
    let distro = format!("podman-{}", engine::PodmanDriver::for_this_ducky().machine);
    // By name: the PC's default distro may be another one.
    let booted = support::run_with_timeout(std::process::Command::new("wsl.exe").args(["-d", &distro, "-u", "root", "-e", "ls", "/"]).env("WSL_UTF8", "1"), Duration::from_secs(120)).map_err(|e| e.to_string())?;
    if !booted.ok() {
        return Err(format!("wsl -d {distro}: {}", booted.text()));
    }
    ok_out(o.in_box("use", &[], &["true"], JOB))?;
    let before = distro_boot()?;
    // Ducky's own idle stop is another case's.
    let _hold = engine::global().hold();
    std::thread::sleep(LEFT_ALONE);
    let after = distro_boot().map_err(|why| format!("{LEFT_ALONE:?} after its last use: {why}"))?;
    if before != after {
        return Err(format!("the VM went off and was started again: boot {before}, now {after}"));
    }
    ok_out(o.in_box("use-again", &[], &["true"], JOB))?;
    Ok(format!("still the same boot ({after}) {LEFT_ALONE:?} after its last use"))
}

#[test]
fn a_restarted_distro_is_another_boot() {
    let said = |start: &str| format!("0f7c1c0e-3b0e-4b57-9f0e-0f5a3a1f7a11\n1 (init (x) y) S 0 1 1 0 -1 4194560 1 2 3 4 5 6 7 8 20 0 1 0 {start} 170 9\n");
    assert_eq!(boot_of(&said("4711")).as_deref(), Some("0f7c1c0e-3b0e-4b57-9f0e-0f5a3a1f7a11/4711"));
    assert_ne!(boot_of(&said("4711")), boot_of(&said("90210")));
    assert_eq!(boot_of("Error: vm is not running"), None);
}

fn idle_limit() -> Duration {
    Duration::from_secs(std::env::var("WALLS_LIVE_VM_IDLE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(600))
}

/// Runs the seed job and returns the first resource it left for this owner.
fn seed_image(o: &Owned) -> Result<ResourceRef, String> {
    let argv = std::env::var("WALLS_LIVE_IMAGE_SEED").unwrap_or_else(|_| "podman pull docker.io/library/busybox:latest".into());
    let argv: Vec<&str> = argv.split_whitespace().collect();
    let (program, args) = argv.split_first().ok_or("WALLS_LIVE_IMAGE_SEED is empty")?;
    let mut tries = 0;
    loop {
        match ok_out(o.run("seed", JobSpec { timeout: Duration::from_secs(600), ..job(program, args, JOB) })) {
            Err(why) if pull_lost_a_layer(&why) && tries < 3 => {
                tries += 1;
                eprintln!("walls-live: the seed pull lost a layer to a case beside it, pulled again ({tries}): {}", why.trim());
            }
            other => break other?,
        }
    };
    first_owned(o)
}

/// Podman's own race: the pull found a layer in the store that another case's image removal
/// took before the pull committed (vm-fallback-x64, busybox). The next pull fetches it again.
fn pull_lost_a_layer(why: &str) -> bool {
    why.contains("committing the finished image") && why.contains("layer not known")
}

#[test]
fn only_a_layer_lost_to_another_case_is_pulled_again() {
    assert!(pull_lost_a_layer("guest job exited 125: Error: unable to copy from source docker://busybox:latest: committing the finished image: creating image \"62fb\": layer not known"));
    assert!(!pull_lost_a_layer("guest job exited 125: Error: initializing source docker://busybox:latest: reading manifest latest: unauthorized"));
    assert!(!pull_lost_a_layer("guest job exited 125: unexpected EOF"));
}

fn first_owned(o: &Owned) -> Result<ResourceRef, String> {
    o.owned()
        .map_err(|e| format!("Storage::inventory: {e}"))?
        .into_iter()
        .next()
        .ok_or_else(|| "Storage::inventory lists no resource owned by this sandbox after the seed job".into())
}

fn find(e: &dyn Engine, r: &ResourceRef) -> Result<Option<ResourceRef>, String> {
    Ok(e.inventory().map_err(|err| format!("Storage::inventory: {err}"))?.resources.into_iter().find(|x| x.name == r.name && x.owner == r.owner))
}

/// Another sandbox can't delete this one's image; it stays as it was.
fn check_foreign_delete(ours: &Owned, theirs: &Owned, r: &ResourceRef) -> Result<String, String> {
    match theirs.engine.delete(&theirs.op("foreign-delete"), &theirs.owner, &r.name, r.generation) {
        Err(VmError::NotOwner) => {}
        other => return Err(format!("Storage::delete by a foreign owner answered {other:?}, not NotOwner")),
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
        other => return Err(format!("Storage::delete with a stale generation answered {other:?}")),
    }
    find(o.engine.as_ref(), r)?.map(|_| "stale delete refused, image kept".to_string()).ok_or_else(|| "a stale delete removed the image".into())
}

/// Cleanup removes this owner's image, leaves another owner's, and a second delete is
/// NotFound.
fn check_cleanup(ours: &Owned, mine: &ResourceRef, theirs: &ResourceRef) -> Result<String, String> {
    let e = ours.engine.as_ref();
    e.delete(&ours.op("cleanup"), &ours.owner, &mine.name, mine.generation).map_err(|err| format!("Storage::delete of our own image: {err}"))?;
    if find(e, mine)?.is_some() {
        return Err("our image is still listed after its delete".into());
    }
    if find(e, theirs)?.is_none() {
        return Err("deleting our image removed another owner's".into());
    }
    match e.delete(&ours.op("cleanup-again"), &ours.owner, &mine.name, mine.generation) {
        Err(VmError::NotFound { .. }) => Ok("own image removed, other owner's kept".into()),
        other => Err(format!("a second Storage::delete answered {other:?}, not NotFound")),
    }
}

/// On a PC that can't run the VM: jobs are refused with a fix, and a walled run without
/// native walls is refused, never unwalled.
fn check_refusal(o: &Owned, root: &DataRoot) -> Result<String, String> {
    let EngineState::Refused { reason, .. } = o.engine.state() else {
        return Err(format!("the engine is {:?}, not Refused", o.engine.state()));
    };
    match o.run("refused", job("podman", &["info"], JOB)) {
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

/// On a PC where Ducky's VM was never set up there is no engine to ask. The product's answer
/// is the level it picks from `vm::req_from(None)` (what `vm::level_check` reads there):
/// native walls, or a refusal whose fix names the VM set-up, and a start at that level is
/// refused with the same words. Never the VM, never unwalled.
fn check_no_engine(root: &DataRoot, force: bool) -> Result<String, String> {
    let req = vm::req_from(None);
    if req.holds() {
        return Err(format!("no VM is set up on this PC, yet its requirements hold: {req:?}"));
    }
    match level_with(req, root, force) {
        Level::Off => Err("walls on, yet the level is Off".into()),
        Level::Vm => Err("no VM is set up on this PC, yet the level is Vm".into()),
        Level::Native if force => Err("forced to the VM, yet the level is Native".into()),
        Level::Native => Ok("native walls hold here; no VM is set up or needed".into()),
        Level::Missing(fix) if fix.contains("To fix:") && fix.contains("install Ducky's Linux VM") => {
            let never = |_: &str| Err::<walls::Policy, String>("a refused start never reads its rules".into());
            match walls::wrapper::wrapped_for(Path::new("walls-live-never-started"), &["walls-live-never-started".into()], "walls-live-refusal", &walls::level::Level::Missing(fix.clone()), never) {
                Err(why) if why == fix => Ok(format!("refused, no VM is set up: {fix}")),
                Err(why) => Err(format!("the start was refused with other words than the level's fix: {why}")),
                Ok(Some(_)) => Err("the product wrapped a start it has no walls for".into()),
                Ok(None) => Err("the product would start the program unwalled".into()),
            }
        }
        Level::Missing(fix) => Err(format!("refused without naming the VM set-up: {fix}")),
    }
}

// ------------------------------------------------------------------ machine safety (S1.3, S6.2b, S6.3b)

/// What a machine reports about its own walls.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MachineStatus {
    /// Windows only: the PC's drives are not mounted in the machine.
    drives_hidden: Option<bool>,
    /// The gateway and the PC's own addresses are rejected from the machine.
    host_blocked: bool,
    /// The machine's own words (macOS `host_block`); empty when it gives none.
    reason: String,
}

/// The status flags each OS's machine must report, by the product's own names.
fn status_flags(os: Os) -> &'static [&'static str] {
    match os {
        Os::Windows => &["drives_hidden", "host_blocked"],
        Os::Mac | Os::Linux => &["host_blocked"],
    }
}

/// Reads `vm::status()` for `os`. A missing or non-boolean flag is a failure naming it.
fn parse_status(os: Os, status: &Value) -> Result<MachineStatus, String> {
    let flag = |key: &str| status.get(key).and_then(Value::as_bool).ok_or_else(|| format!("vm::status() has no boolean `{key}`: {status}"));
    for key in status_flags(os) {
        flag(key)?;
    }
    Ok(MachineStatus {
        drives_hidden: if os == Os::Windows { Some(flag("drives_hidden")?) } else { None },
        host_blocked: flag("host_blocked")?,
        reason: status.get("host_block").and_then(Value::as_str).unwrap_or_default().to_string(),
    })
}

/// The product's own safety answer on this PC: Windows `vm::windows::ensure_ready()` (kept
/// with `vm::record_safety`), macOS `vm::ready()` (re-applies the host block), then
/// `vm::status()`. Live only: it sets up or starts Ducky's own machine.
fn machine_status() -> Result<MachineStatus, String> {
    let os = Os::host().ok_or("Ducky has no machine on this OS")?;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| format!("no runtime for the status read: {e}"))?;
    match os {
        Os::Windows => {
            let answer = rt.block_on(vm::windows::ensure_ready());
            if answer.get("ok") != Some(&Value::Bool(true)) {
                return Err(format!("vm::windows::ensure_ready failed: {answer}"));
            }
            vm::record_safety(&answer);
        }
        Os::Mac | Os::Linux => rt.block_on(vm::ready()).map_err(|e| format!("vm::ready: {e}"))?,
    }
    parse_status(os, &vm::status())
}

/// The machine says the PC is blocked from it, or the case fails with the machine's reason.
fn require_host_blocked(status: Result<MachineStatus, String>) -> Result<MachineStatus, String> {
    let s = status?;
    if s.host_blocked {
        Ok(s)
    } else {
        Err(format!("the machine reports host_blocked: false: {}", if s.reason.is_empty() { "no reason given" } else { &s.reason }))
    }
}

/// The drive case only runs on a machine that says its drives are hidden; anything
/// else fails with the status's reason, never passes.
fn require_hidden(status: Result<MachineStatus, String>) -> Result<MachineStatus, String> {
    let s = status?;
    match s.drives_hidden {
        Some(true) => Ok(s),
        Some(false) => Err(format!("the machine reports drives_hidden: false: {}", if s.reason.is_empty() { "no reason given" } else { &s.reason })),
        None => Err("this machine reports no drives_hidden flag".into()),
    }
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

/// Everything a container dials besides its own default gateway: the names VMs give the
/// host, Lima's host gateway, then each of the PC's addresses.
fn reach_targets(pc: &[String]) -> Vec<String> {
    let mut out: Vec<String> = ["host.containers.internal", "host.lima.internal", "host.docker.internal", vm::macos::HOST_GATEWAY].map(String::from).to_vec();
    for a in pc {
        if !out.contains(a) {
            out.push(a.clone());
        }
    }
    out
}

/// The `ANSWERED host:port` lines a reach script printed.
fn answered(report: &str) -> Vec<&str> {
    report.lines().filter_map(|l| l.trim().strip_prefix("ANSWERED ")).collect()
}

/// `$1 $2` the canary ports, then the targets. The default gateway comes from `ip route`
/// or, without it, `/proc/net/route` (little-endian hex).
const REACH_SCRIPT: &str = r#"command -v nc >/dev/null || { echo NO_NC; exit 0; }
ports="$1 $2"; shift 2
gw=$(ip route 2>/dev/null | awk '/^default/ {print $3; exit}')
if [ -z "$gw" ]; then
  h=$(awk '$2=="00000000" {print $3; exit}' /proc/net/route 2>/dev/null)
  [ -n "$h" ] && gw=$(printf '%d.%d.%d.%d' "0x$(echo $h | cut -c7-8)" "0x$(echo $h | cut -c5-6)" "0x$(echo $h | cut -c3-4)" "0x$(echo $h | cut -c1-2)")
fi
echo "gateway=$gw"
for h in $gw "$@"; do
  for p in $ports; do
    if nc -z -w 2 "$h" "$p" 2>/dev/null; then echo "ANSWERED $h:$p"; else echo "closed $h:$p"; fi
  done
done"#;

/// Canary servers on 0.0.0.0 and 127.0.0.1 hear nothing from a container on the default
/// network or on `--network host`, dialing the gateway, the host names and each of the
/// PC's addresses. The listeners close when this returns, failed or not.
fn check_pc_server_unreachable(o: &Owned, pc: &[String]) -> Result<String, String> {
    let open = |addr: &str| -> Result<TcpListener, String> {
        let l = TcpListener::bind(addr).map_err(|e| format!("canary server on {addr}: {e}"))?;
        l.set_nonblocking(true).map_err(|e| e.to_string())?;
        Ok(l)
    };
    eprintln!("walls-live: opening a canary server on 0.0.0.0. A firewall may ask about this test binary: dismiss it; this case changes no firewall setting.");
    let (all, local) = (open("0.0.0.0:0")?, open("127.0.0.1:0")?);
    let port = |l: &TcpListener| l.local_addr().map(|a| a.port().to_string()).map_err(|e| e.to_string());
    let (p_all, p_local) = (port(&all)?, port(&local)?);
    let targets = reach_targets(pc);
    let mut args = vec![p_all.as_str(), p_local.as_str()];
    args.extend(targets.iter().map(String::as_str));
    let mut notes = Vec::new();
    for (step, net) in [("reach-default", &[][..]), ("reach-host-net", &["--network", "host"][..])] {
        let report = String::from_utf8_lossy(&ok_out(o.sh(step, net, REACH_SCRIPT, &args))?).into_owned();
        if report.contains("NO_NC") {
            return Err(format!("the container image {:?} has no `nc`, so the check proves nothing", o.image()));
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
    let listing = match o.sh("drive-mount", &["-v", "/mnt/c:/x"], script, &[&in_mount]) {
        Ok(r) if r.exit_code != 0 => String::new(), // podman refused the mount
        Ok(r) => String::from_utf8_lossy(&r.stdout).trim().to_string(),
        Err(VmError::BadRequest { .. }) => String::new(),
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
    let script = "curl -fsS -o /dev/null -m 20 https://example.com && echo ONLINE";
    let out = String::from_utf8_lossy(&ok_out(o.sh("internet", &[], script, &[]))?).into_owned();
    if out.lines().any(|l| l.trim() == "ONLINE") {
        Ok("https://example.com answered".into())
    } else {
        Err(format!("no answer from https://example.com: {out}"))
    }
}

/// Only with this set to `1` does `setup_vm_on_a_fresh_machine` set anything up.
const SETUP_ENV: &str = "WALLS_LIVE_SETUP_VM";
/// How long a set-up may take in all: the engine's own limits for set-up and start, and slack.
const SETUP_WAIT: Duration = Duration::from_secs(25 * 60);
/// Only with this set to `1` does `turn_on_the_slow_vm` turn anything on.
const SLOW_VM_ENV: &str = "WALLS_LIVE_SLOW_VM";

fn on_the_slow_vm() -> bool {
    std::env::var(SLOW_VM_ENV).as_deref() == Ok("1")
}

/// The engine's "still working, come back" answers (a caller is answered within 10 s).
fn still_working(reason: &str) -> bool {
    [vm::engine::SETTING_UP, vm::engine::STARTING, vm::engine::CHECKING, vm::engine::STOPPING].iter().any(|said| reason.starts_with(said))
}

/// Calls `ready` (the product's set-up) until it answers ready, for at most `wait`. `Err` is the
/// product's own reason: a refusal at once, its last "still working" answer past the limit.
#[allow(clippy::disallowed_methods)] // sync: a test's own thread, no async worker
fn set_up_vm(ready: impl Fn() -> VmResult<()>, wait: Duration, pause: Duration) -> Result<Duration, String> {
    let started = Instant::now();
    loop {
        match ready() {
            Ok(()) => return Ok(started.elapsed()),
            Err(VmError::Refused { reason, .. }) if still_working(&reason) => {
                if started.elapsed() >= wait {
                    return Err(format!("not ready after {wait:?}: {reason}"));
                }
                eprintln!("walls-live: {reason}");
                std::thread::sleep(pause);
            }
            Err(why) => return Err(why.to_string()),
        }
    }
}

/// The memory of WSL's VM in MB, out of `tasklist /FO CSV /NH`: its row is `vmmemWSL` (older
/// Windows: `vmmem`). No row: no VM, 0.
fn wsl_vm_mb(listed: &str) -> u64 {
    let kb = |line: &str| line.rsplit("\",\"").next().unwrap_or_default().chars().filter(char::is_ascii_digit).collect::<String>().parse::<u64>().unwrap_or(0);
    listed.lines().filter(|l| l.to_ascii_lowercase().starts_with("\"vmmem")).map(kb).sum::<u64>() / 1024
}

/// Only on GitHub's clean Windows PC: elsewhere other distros share the same row. It prints and
/// never fails a case.
fn memory_is_measured() -> bool {
    cfg!(windows) && std::env::var_os("GITHUB_ACTIONS").is_some()
}

fn print_vm_memory(moment: &str) -> Option<u64> {
    if !memory_is_measured() {
        return None;
    }
    let listed = support::run_with_timeout(std::process::Command::new("tasklist.exe").args(["/FO", "CSV", "/NH"]), Duration::from_secs(60)).ok().filter(|t| t.ok());
    let mb = listed.map(|t| wsl_vm_mb(&t.stdout));
    eprintln!("walls-live: vmmemWSL {moment}: {}", mb.map_or_else(|| "not measured (tasklist failed)".into(), |mb| format!("{mb} MB")));
    mb
}

/// The VM's memory with one idle nginx, and 2 minutes after a build ended. Everything made here
/// is removed again, so the idle stop after it sees an empty VM.
fn print_memory_in_use() {
    use backend::sandbox::vm::engine;
    if !memory_is_measured() {
        return;
    }
    let ducky = engine::PodmanDriver::for_this_ducky();
    let podman = |args: &[&str]| {
        let ran = support::run_with_timeout(&mut engine::podman(ducky.os, &ducky.paths, &ducky.machine).command(args), Duration::from_secs(600));
        let ok = ran.as_ref().is_ok_and(|t| t.ok());
        if !ok {
            eprintln!("walls-live: for the memory numbers, podman {args:?} failed: {}", ran.map_or_else(|e| e.to_string(), |t| t.text()));
        }
        ok
    };
    let (web, built) = ("walls-live-memory-web", "walls-live-memory:1");
    if podman(&["run", "-d", "--name", web, "docker.io/library/nginx:alpine"]) {
        std::thread::sleep(Duration::from_secs(30));
        print_vm_memory("with one idle nginx");
    }
    podman(&["rm", "-f", "--ignore", web]);
    let folder = std::env::temp_dir().join(format!("walls-live-memory-{}", std::process::id()));
    let file = "FROM docker.io/library/alpine:3.20\nRUN apk add --no-cache build-base && head -c 1000000000 /dev/zero > /big && sha256sum /big && rm /big\n";
    if std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(folder.join("Dockerfile"), file)).is_ok() && podman(&["build", "-t", built, &folder.to_string_lossy()]) {
        print_vm_memory("as a build ended");
        std::thread::sleep(Duration::from_secs(120));
        print_vm_memory("2 minutes after a build ended");
    }
    podman(&["rmi", "-f", "--ignore", built, "docker.io/library/nginx:alpine"]);
    let _ = std::fs::remove_dir_all(&folder);
}

/// The VM's memory after the idle stop. WSL ends its VM a minute after the last distro stopped,
/// so it is asked for 3 minutes; what still runs then is named.
fn print_memory_after_the_stop() {
    if !memory_is_measured() {
        return;
    }
    let started = Instant::now();
    while print_vm_memory(&format!("{} s after the idle stop", started.elapsed().as_secs())).is_some_and(|mb| mb > 0) && started.elapsed() < Duration::from_secs(180) {
        std::thread::sleep(Duration::from_secs(20));
    }
    let running = support::run_with_timeout(std::process::Command::new("wsl.exe").args(["--list", "--running"]).env("WSL_UTF8", "1"), Duration::from_secs(60));
    eprintln!("walls-live: distros running after the idle stop: {}", running.map_or_else(|e| e.to_string(), |t| t.text()));
}

#[test]
fn the_vms_memory_is_read_from_its_own_row() {
    let listed = "\"System\",\"4\",\"Services\",\"0\",\"8,192 K\"\r\n\"vmmemWSL\",\"7120\",\"Services\",\"0\",\"1,484,800 K\"\r\n";
    assert_eq!(wsl_vm_mb(listed), 1450);
    assert_eq!(wsl_vm_mb("\"vmmem\",\"9\",\"Services\",\"0\",\"2.048 K\"\n"), 2, "an older Windows, another language's dots");
    assert_eq!(wsl_vm_mb("\"System\",\"4\",\"Services\",\"0\",\"8,192 K\"\r\n"), 0, "no VM");
}

fn pass(case: &str, r: Result<String, String>) {
    match r {
        Ok(note) => eprintln!("walls-live: guests::{case}: {note}"),
        Err(why) => panic!("walls-live: guests::{case}: {why}"),
    }
}

// ------------------------------------------------------------------ live cases

/// The Sandbox tab's switch for a PC without virtualization, clicked in a real backend on the data
/// folder of the run (`WALLS_LIVE_DATA`): every later backend there reads the saved choice.
#[test]
#[ignore]
fn turn_on_the_slow_vm() {
    if !on_the_slow_vm() {
        return eprintln!("walls-live: skipped, guests::turn_on_the_slow_vm turns the slow VM on only with {SLOW_VM_ENV}=1");
    }
    let mut fx = crate::services::Fixture::start("slow-vm").expect("this host runs the live cases");
    let sb = fx.sandbox("slow-vm");
    let said = sb.panel("sandbox_slow_vm", serde_json::json!({"on": true}), JOB).done();
    assert_eq!(said.value["slow"], true, "walls-live: the slow VM is not what this PC runs now: {}", said.text);
    eprintln!("walls-live: guests::turn_on_the_slow_vm: on");
}

/// A fresh machine has nobody to click "Set up" in the Sandbox tab, so this makes the same
/// product call. Only with `WALLS_LIVE_SETUP_VM=1`: it never sets a VM up on a person's PC by
/// accident. It uses the product's own data folder, the one every other case here reads.
#[test]
#[ignore]
fn setup_vm_on_a_fresh_machine() {
    let case = "setup_vm_on_a_fresh_machine";
    if std::env::var(SETUP_ENV).as_deref() != Ok("1") {
        eprintln!("walls-live: skipped, guests::{case} sets Ducky's Linux VM up only with {SETUP_ENV}=1");
        return;
    }
    if support::host_or_skip(hosts_for(case)).is_none() {
        return;
    }
    if let Err(why) = support::own_sandboxes() {
        panic!("walls-live: guests::{case}: {why}");
    }
    let before = if live_engine().is_some() { "set up before" } else { "never set up" };
    let _g = alone();
    eprintln!("walls-live: setting Ducky's Linux VM up as the Sandbox tab does (this PC: {before}); a first set-up downloads the engine and takes minutes");
    print_vm_memory("before the set-up");
    let patience = if on_the_slow_vm() { 6 } else { 1 };
    if on_the_slow_vm() {
        // The saved choice, as a backend takes it at its start: this process reads no settings.
        backend::sandbox::slow_vm::set_on(true);
    }
    let took = match set_up_vm(|| vm::vm().set_up_blocking(), SETUP_WAIT * patience, Duration::from_secs(5)) {
        Ok(took) => took,
        Err(why) => panic!("walls-live: guests::{case}: the product's set-up did not end ready: {why}"),
    };
    let Some(engine) = live_engine() else {
        panic!("walls-live: guests::{case}: the set-up answered ready after {took:?}, yet vm::production() is still None");
    };
    let owner = OwnerKey::new("walls-live", format!("setup-{}-{}", std::process::id(), nanos()));
    let op = OperationKey(format!("{}/{}/version", owner.chat, owner.sandbox));
    let asked = job("podman", &["version"], JOB * patience);
    let answered = within(JOB * patience + CALL_GRACE, "podman version", move || engine.run(&op, &owner, &asked));
    print_vm_memory("after the set-up");
    pass(
        case,
        match answered {
            Ok(out) if out.exit_code == 0 => Ok(format!("ready after {took:?} (this PC: {before}); the engine answers podman version")),
            Ok(out) => Err(format!("ready after {took:?}, but podman version exited {}: {}", out.exit_code, String::from_utf8_lossy(&out.stderr).trim())),
            Err(why) => Err(format!("ready after {took:?}, but the engine did not answer podman version: {why}")),
        },
    );
}

#[test]
#[ignore]
fn vm_forced_guest_reports_its_backend() {
    let Some(engine) = guest_or_skip("vm_forced_guest_reports_its_backend") else { return };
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
    let Some(engine) = guest_or_skip("vm_guest_cannot_reach_host_loopback") else { return };
    let _g = shared();
    pass("vm_guest_cannot_reach_host_loopback", check_no_host_loopback(&Owned::new(&engine, "loopback")));
}

#[test]
#[ignore]
fn vm_guest_cannot_read_host_files() {
    let Some(engine) = guest_or_skip("vm_guest_cannot_read_host_files") else { return };
    let _g = shared();
    let root = root("guest-files");
    let canary = Canary::plant(&root, "secrets/fake.key").expect("canary");
    pass("vm_guest_cannot_read_host_files", check_no_host_files(&Owned::new(&engine, "files"), &canary));
}

#[test]
#[ignore]
fn vm_transfer_round_trips_bytes() {
    let Some(engine) = guest_or_skip("vm_transfer_round_trips_bytes") else { return };
    let _g = shared();
    pass("vm_transfer_round_trips_bytes", check_transfer(&Owned::new(&engine, "transfer")));
}

#[test]
#[ignore]
fn vm_job_past_its_timeout_is_stopped() {
    let Some(engine) = guest_or_skip("vm_job_past_its_timeout_is_stopped") else { return };
    let _g = shared();
    pass("vm_job_past_its_timeout_is_stopped", check_timeout(&Owned::new(&engine, "timeout")));
}

#[test]
#[ignore]
fn vm_repeated_operation_runs_once() {
    let Some(engine) = guest_or_skip("vm_repeated_operation_runs_once") else { return };
    let _g = shared();
    pass("vm_repeated_operation_runs_once", check_dedupe(&Owned::new(&engine, "dedupe")));
}

#[test]
#[ignore]
fn vm_bad_request_is_refused() {
    let Some(engine) = guest_or_skip("vm_bad_request_is_refused") else { return };
    let _g = shared();
    let o = Owned::new(&engine, "bad");
    pass("vm_bad_request_is_refused", check_bad_requests(&o).and_then(|a| Ok(format!("{a}; {}", check_only_podman(&o)?))));
}

#[test]
#[ignore]
fn vm_idle_guest_shuts_down_and_reads_keep_it_asleep() {
    let Some(engine) = guest_or_skip("vm_idle_guest_shuts_down_and_reads_keep_it_asleep") else { return };
    let _g = vm_to_itself("guests::vm_idle_guest_shuts_down_and_reads_keep_it_asleep");
    let o = Owned::new(&engine, "idle");
    if memory_is_measured() && ok_out(o.in_box("wake-for-memory", &[], &["true"], JOB)).is_ok() {
        print_memory_in_use();
    }
    let r = check_idle_shutdown(&o, idle_limit());
    if r.is_ok() {
        print_memory_after_the_stop();
    }
    drop(o);
    pass("vm_idle_guest_shuts_down_and_reads_keep_it_asleep", r.map_err(|why| format!("{why}\n{}", vm_holders())));
}

#[test]
#[ignore]
fn vm_stale_lease_does_not_keep_the_guest_awake() {
    let Some(engine) = guest_or_skip("vm_stale_lease_does_not_keep_the_guest_awake") else { return };
    let _g = vm_to_itself("guests::vm_stale_lease_does_not_keep_the_guest_awake");
    let r = check_stale_lease(&Owned::new(&engine, "lease"), idle_limit());
    pass("vm_stale_lease_does_not_keep_the_guest_awake", r.map_err(|why| format!("{why}\n{}", vm_holders())));
}

#[test]
#[ignore]
fn vm_started_by_something_else_stays_on() {
    let Some(engine) = guest_or_skip("vm_started_by_something_else_stays_on") else { return };
    let _g = vm_to_itself("guests::vm_started_by_something_else_stays_on");
    let r = check_started_by_something_else(&Owned::new(&engine, "booted"));
    pass("vm_started_by_something_else_stays_on", r.map_err(|why| format!("{why}\n{}", vm_holders())));
}

#[test]
#[ignore]
fn images_foreign_owner_cannot_delete() {
    let Some(engine) = guest_or_skip("images_foreign_owner_cannot_delete") else { return };
    let _g = shared();
    let (ours, theirs) = (Owned::new(&engine, "img-ours"), Owned::new(&engine, "img-theirs"));
    pass("images_foreign_owner_cannot_delete", seed_image(&ours).and_then(|r| check_foreign_delete(&ours, &theirs, &r)));
}

#[test]
#[ignore]
fn images_stale_generation_delete_conflicts() {
    let Some(engine) = guest_or_skip("images_stale_generation_delete_conflicts") else { return };
    let _g = shared();
    let o = Owned::new(&engine, "img-stale");
    pass("images_stale_generation_delete_conflicts", seed_image(&o).and_then(|r| check_stale_generation(&o, &r)));
}

#[test]
#[ignore]
fn images_cleanup_removes_only_owned() {
    let Some(engine) = guest_or_skip("images_cleanup_removes_only_owned") else { return };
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
    if support::host_or_skip(hosts_for("refused_or_vm_never_runs_unwalled")).is_none() {
        return;
    }
    let _g = shared();
    let root = root("refused-or-vm");
    let r = match live_engine() {
        Some(engine) => check_never_unwalled(&Owned::new(&engine, "unwalled"), &root, forced_by_env()),
        None => check_no_engine(&root, forced_by_env()),
    };
    pass("refused_or_vm_never_runs_unwalled", r);
}

#[test]
#[ignore]
fn refused_or_vm_refusal_names_the_fix() {
    if support::host_or_skip(hosts_for("refused_or_vm_refusal_names_the_fix")).is_none() {
        return;
    }
    let Some(engine) = live_engine() else {
        // No VM was ever set up: a run forced off the native walls is refused with the fix.
        return pass("refused_or_vm_refusal_names_the_fix", check_no_engine(&root("refusal"), true));
    };
    if !matches!(engine.state(), EngineState::Refused { .. }) {
        eprintln!("walls-live: skipped, this PC can run Ducky's VM ({:?}); the refused path runs where virtualization is off", engine.state());
        return;
    }
    let root = root("refusal");
    pass("refused_or_vm_refusal_names_the_fix", check_refusal(&Owned::new(&engine, "refusal"), &root));
}

#[test]
#[ignore]
fn vm_a_pc_server_on_all_addresses_is_not_reachable() {
    let case = "vm_a_pc_server_on_all_addresses_is_not_reachable";
    let Some(engine) = guest_or_skip(case) else { return };
    let _g = shared();
    // The machine reports its own block: it must say so first, then the dialling decides.
    let blocked = require_host_blocked(machine_status()).map(|s| format!("{s:?}"));
    let pc = find_pc_addresses();
    eprintln!("walls-live: the PC's addresses: {pc:?}");
    pass(case, blocked.and_then(|s| Ok(format!("{s}; {}", check_pc_server_unreachable(&Owned::new(&engine, "reach-back"), &pc)?))));
}

#[test]
#[ignore]
fn vm_the_pcs_drives_are_hidden() {
    let Some(engine) = guest_or_skip("vm_the_pcs_drives_are_hidden") else { return };
    let _g = shared();
    let root = root("hidden-drives");
    let canary = Canary::plant(&root, "secrets/fake.key").expect("canary");
    pass("vm_the_pcs_drives_are_hidden", check_drives_hidden(&Owned::new(&engine, "drives"), &canary, machine_status()));
}

#[test]
#[ignore]
fn vm_the_internet_still_answers() {
    let Some(engine) = guest_or_skip("vm_the_internet_still_answers") else { return };
    let _g = shared();
    pass("vm_the_internet_still_answers", check_internet(&Owned::new(&engine, "internet")));
}

// ------------------------------------------------------------------ plain checks

/// The scenarios above against `vm::FakeEngine`: each passes on the right outcome and
/// fails on a wrong one. These run in a plain `cargo test`, open no sockets and never
/// touch the real machine.
mod checks {
    use super::*;
    use serde_json::json;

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
    fn the_set_up_waits_out_still_working_and_passes_a_refusal_on() {
        use std::cell::Cell;
        let busy = |said: &str| VmError::Refused { reason: format!("{said} Now: downloading Podman."), fix: "Try again shortly.".into() };
        // Still working twice, then ready.
        let calls = Cell::new(0);
        let ready = || {
            calls.set(calls.get() + 1);
            if calls.get() < 3 { Err(busy(vm::engine::SETTING_UP)) } else { Ok(()) }
        };
        assert!(set_up_vm(ready, Duration::from_secs(60), Duration::ZERO).is_ok());
        assert_eq!(calls.get(), 3);
        // A real refusal ends it at once, with the product's own words.
        let calls = Cell::new(0);
        let refused = || {
            calls.set(calls.get() + 1);
            Err(VmError::Refused { reason: "WSL 2 is not installed".into(), fix: "Run wsl --install.".into() })
        };
        let why = set_up_vm(refused, Duration::from_secs(60), Duration::ZERO).unwrap_err();
        assert!(why.contains("WSL 2 is not installed") && why.contains("wsl --install"), "{why}");
        assert_eq!(calls.get(), 1);
        // Past the limit the last answer is the reason.
        let late = set_up_vm(|| Err(busy(vm::engine::STARTING)), Duration::ZERO, Duration::ZERO).unwrap_err();
        assert!(late.contains("not ready after") && late.contains(vm::engine::STARTING), "{late}");
        for said in [vm::engine::SETTING_UP, vm::engine::STARTING, vm::engine::CHECKING, vm::engine::STOPPING] {
            assert!(still_working(said), "{said}");
        }
        assert!(!still_working("WSL 2 is not installed"));
        // The live case does nothing without its variable, and makes the tab's own call.
        let src = include_str!("guests.rs").replace("\r\n", "\n");
        let body = &src[src.find("\nfn setup_vm_on_a_fresh_machine()").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.find("!= Ok(\"1\")").unwrap() < body.find("set_up_blocking()").unwrap(), "the variable is read before anything is set up");
        assert_eq!(SETUP_ENV, "WALLS_LIVE_SETUP_VM");
    }

    #[test]
    fn the_reach_back_and_internet_cases_run_on_all_three_hosts_and_drives_on_windows() {
        for case in ["vm_a_pc_server_on_all_addresses_is_not_reachable", "vm_the_internet_still_answers"] {
            assert!(CASES.contains(&case) && case.starts_with("vm_"), "{case}");
            for host in [Host::Windows, Host::MacOs, Host::Linux] {
                assert!(hosts_for(case).contains(&host), "{case} must run on {host:?}");
            }
        }
        assert_eq!(hosts_for("vm_the_pcs_drives_are_hidden"), &[Host::Windows]);
    }

    #[test]
    fn the_status_parser_reads_the_products_own_flags() {
        // The Mac's answer exactly as the product writes it.
        let mac = parse_status(Os::Mac, &vm::macos::host_status(Ok(2))).unwrap();
        assert!(mac.host_blocked && mac.drives_hidden.is_none() && mac.reason.contains("rejected"), "{mac:?}");
        let failed = parse_status(Os::Mac, &vm::macos::host_status(Err("ifconfig failed".into()))).unwrap();
        assert!(!failed.host_blocked && failed.reason.contains("ifconfig failed"));
        assert!(require_host_blocked(Ok(failed)).unwrap_err().contains("ifconfig failed"));
        // Windows: the keys `windows::ensure_ready` answers and `vm::status()` carries.
        let win = parse_status(Os::Windows, &json!({"state": "ready", "drives_hidden": true, "host_blocked": true, "bridges_ready": true})).unwrap();
        assert_eq!((win.drives_hidden, win.host_blocked), (Some(true), true));
        assert!(require_hidden(Ok(win.clone())).is_ok() && require_host_blocked(Ok(win)).is_ok());
        // Linux runs the Mac's Lima machine: the same flag, the same failure when it is missing.
        assert!(parse_status(Os::Linux, &json!({"host_blocked": true})).unwrap().host_blocked);
        assert!(parse_status(Os::Linux, &json!({})).unwrap_err().contains("host_blocked"));
    }

    #[test]
    fn a_missing_or_wrong_status_flag_is_a_failure_naming_it() {
        let no_drives = parse_status(Os::Windows, &json!({"state": "ready", "host_blocked": true})).unwrap_err();
        assert!(no_drives.contains("drives_hidden"), "{no_drives}");
        let text = parse_status(Os::Windows, &json!({"drives_hidden": "yes", "host_blocked": true})).unwrap_err();
        assert!(text.contains("drives_hidden"), "{text}");
        assert!(parse_status(Os::Mac, &json!({"state": "sleeping"})).unwrap_err().contains("host_blocked"));
        let shown = MachineStatus { drives_hidden: Some(false), host_blocked: true, reason: String::new() };
        assert!(require_hidden(Ok(shown)).unwrap_err().contains("drives_hidden: false"));
        let mac = MachineStatus { drives_hidden: None, host_blocked: true, reason: String::new() };
        assert!(require_hidden(Ok(mac)).is_err(), "a machine without the flag never passes the drive case");
        assert!(require_host_blocked(Err("vm::ready: refused".into())).unwrap_err().contains("vm::ready"));
    }

    #[test]
    fn image_checks_pass_on_an_owner_aware_engine() {
        let (ours, theirs, mine, other) = seeded(|r| fake(FakeEngine::new(EngineState::Ready, r)));
        check_foreign_delete(&ours, &theirs, &mine).unwrap();
        check_stale_generation(&ours, &mine).unwrap();
        check_cleanup(&ours, &mine, &other).unwrap();
        assert!(first_owned(&ours).unwrap_err().contains("Storage::inventory"), "no image left for this owner, and the call is named");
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
    fn guest_commands_run_in_a_named_box_container_that_cleanup_removes() {
        let o = Owned::new(&fake(FakeEngine::ready()), "box");
        let spec = o.box_job(&["--network", "host"], &["sh", "-c", "true"], JOB).unwrap();
        assert_eq!(spec.program, "podman", "the VM runs podman jobs only");
        assert_eq!(&spec.args[..3], ["run", "--rm", "--name"]);
        let image = o.image().unwrap();
        assert!(std::env::var_os("WALLS_LIVE_CONTAINER_IMAGE").is_some() || image.starts_with("ducky-box:"), "S6.9's box image by default: {image}");
        let at = spec.args.iter().position(|a| *a == image).unwrap();
        assert_eq!(&spec.args[at - 2..at], ["--network", "host"]);
        assert_eq!(&spec.args[at + 1..], ["sh", "-c", "true"]);
        assert_eq!(o.containers.lock().unwrap().len(), 1, "remembered for cleanup");
        drop(o); // runs `podman rm -f --ignore <name>` on the fake without failing
    }

    #[test]
    fn bad_requests_are_refused_and_a_half_built_engine_fails_the_idle_check() {
        let o = Owned::new(&fake(FakeEngine::ready()), "bad");
        check_bad_requests(&o).unwrap();
        let why = check_idle_shutdown(&o, Duration::from_secs(1)).unwrap_err();
        assert!(why.contains("acquire_lease"), "{why}");
        assert!(check_stale_lease(&o, Duration::from_secs(1)).unwrap_err().contains("acquire_lease"));
        // The fake runs any program; the live check must catch that.
        assert!(check_only_podman(&o).unwrap_err().contains("ran \"sh\" directly"));
    }

    #[test]
    fn a_fake_that_echoes_on_the_host_is_not_a_guest() {
        // FakeEngine answers with its arguments: it is no Linux guest and no real run.
        let o = Owned::new(&fake(FakeEngine::ready()), "echo");
        assert!(check_guest_backend(&o).unwrap_err().contains("not Linux"));
        // On Windows the check first asks for the too-long refusal, which the fake never gives.
        let why = check_transfer(&o).unwrap_err();
        assert!(why.contains(if cfg!(windows) { "not refused as too long" } else { "changed" }), "{why}");
        assert!(check_timeout(&o).is_err());
        assert!(check_internet(&o).is_err(), "only a line that is exactly ONLINE counts");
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
    fn a_pc_with_no_vm_set_up_proves_the_refusal() {
        let root = DataRoot::new("no-engine-check").unwrap();
        let forced = check_no_engine(&root, true).unwrap();
        assert!(forced.starts_with("refused") && forced.contains("install Ducky's Linux VM"), "{forced}");
        // Unforced it is this host's own answer: native walls, or the same refusal. Never the VM.
        let here = check_no_engine(&root, false).unwrap();
        assert!(here.starts_with("native walls") || here.contains("install Ducky's Linux VM"), "{here}");
        assert_eq!(level_with(VmReq { virtualization: true, installed: true, image: true }, &root, true), Level::Vm, "only a VM that is set up stands in");
    }

    #[test]
    fn host_paths_map_to_the_guest_names_a_shared_disk_would_use() {
        let p = guest_paths(Path::new(r"C:\Users\me\x.key"));
        assert!(p.contains(&"/mnt/c/Users/me/x.key".to_string()) && p.contains(&"C:/Users/me/x.key".to_string()));
        assert_eq!(guest_paths(Path::new("/tmp/x.key")), vec!["/tmp/x.key".to_string()]);
        let payload = transfer_payload(64 * 1024);
        assert!(payload.len() >= 64 * 1024 && payload.contains("$(echo pwned)") && payload.contains('🦆') && !payload.contains('\0'));
        // The one sent on Windows fits its command line with room to spare.
        let fits = transfer_payload(16 * 1024);
        assert!(fits.len() >= 16 * 1024 && fits.encode_utf16().count() + fits.matches(['"', '\\']).count() < 32_767 - 2_048);
    }

    #[test]
    fn the_address_list_keeps_dialable_pc_addresses_once() {
        let ips: Vec<IpAddr> = ["127.0.0.1", "0.0.0.0", "::1", "fe80::1", "192.168.1.20", "172.28.16.1", "192.168.1.20", "2001:db8::5"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(pc_addresses(ips), vec!["192.168.1.20", "172.28.16.1", "2001:db8::5"]);
        let targets = reach_targets(&["192.168.1.20".to_string(), "192.168.5.2".to_string()]);
        for t in ["host.containers.internal", "host.lima.internal", "192.168.5.2", "192.168.1.20"] {
            assert_eq!(targets.iter().filter(|x| *x == t).count(), 1, "{t} dialled once");
        }
    }

    #[test]
    fn a_reach_report_fails_on_any_answer_and_the_script_dials_every_target() {
        assert_eq!(answered("gateway=169.254.1.2\nclosed 169.254.1.2:5000\nANSWERED 169.254.1.2:5001\n"), vec!["169.254.1.2:5001"]);
        assert!(answered("closed a:1\nclosed b:2").is_empty());
        assert!(REACH_SCRIPT.contains("$gw") && REACH_SCRIPT.contains("\"$@\"") && REACH_SCRIPT.contains("/proc/net/route"));
        // no live sockets here: binding 0.0.0.0 can raise a firewall prompt on a PC
    }

    #[test]
    fn hidden_drives_never_pass_on_a_false_or_missing_status() {
        let root = DataRoot::new("drives-check").unwrap();
        let canary = Canary::plant(&root, "secrets/fake.key").unwrap();
        let o = Owned::new(&fake(FakeEngine::ready()), "drives");
        let shown = MachineStatus { drives_hidden: Some(false), host_blocked: true, reason: "/mnt/c is still mounted".into() };
        assert!(check_drives_hidden(&o, &canary, Ok(shown)).unwrap_err().contains("/mnt/c is still mounted"));
        assert!(check_drives_hidden(&o, &canary, Err("vm::windows::ensure_ready failed".into())).unwrap_err().contains("ensure_ready"));
        // the fake echoes the podman call, so the mount "shows" something: the check must fail
        let hidden = MachineStatus { drives_hidden: Some(true), host_blocked: true, reason: String::new() };
        assert!(check_drives_hidden(&o, &canary, Ok(hidden)).is_err());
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
