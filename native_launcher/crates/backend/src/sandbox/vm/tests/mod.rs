use super::*;
use std::sync::Arc;
use std::time::Duration;

fn owner() -> OwnerKey {
    OwnerKey::new("chat-1", "box-1")
}

#[test]
fn nothing_is_left_out_of_this_version_on_any_os() {
    for what in ALL_LATER {
        assert_eq!(not_in_this_version(what), None, "{what:?}");
        // Linux too: its containers run in Ducky's Lima VM, so nothing refuses up front.
        for os in [Os::Linux, Os::Windows, Os::MacOs] {
            assert_eq!(refusal_on(os, what), None, "{os:?} {what:?}");
        }
    }
}

#[test]
fn set_up_is_not_done_until_the_sandbox_image_is_built() {
    assert_eq!(set_up_answer(Ok(image::BoxImage::Ready("localhost/ducky-box:abc".into()))), Ok(()));
    // Another process still builds it: the tab's "setting up", asked again shortly.
    assert!(matches!(set_up_answer(Ok(image::BoxImage::SettingUp)), Err(VmError::Refused { fix, .. }) if fix == engine::TRY_AGAIN));
    // The guest could not pull the base image (no DNS in a vz guest, Dec 15 2026): refused with the build's own sentence.
    let failed = "The sandbox image could not be built: Error: pinging container registry registry-1.docker.io: lookup registry-1.docker.io: Temporary failure in name resolution";
    match set_up_answer(Err(failed.into())) {
        Err(VmError::Refused { reason, fix }) => assert!(reason == failed && fix != engine::TRY_AGAIN, "{reason} / {fix}"),
        other => panic!("{other:?}"),
    }
    // The tab's start and the set-up check both go through it.
    let product = crate::sandbox::SOURCE;
    assert!(product.contains("actions::vm_start(&actions::START, &click, actions::START_ANSWER, || vm::vm().set_up_blocking())"));
}

fn job() -> JobSpec {
    JobSpec {
        program: "echo".into(),
        args: vec!["a b".into(), "c".into()],
        cwd: None,
        env: Vec::new(),
        timeout: Duration::from_secs(5),
    }
}

// ---- the real engine behind the interface (engine::tests' fake driver)

use engine::tests::FakeDriver;
use serde_json::json;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

fn vm_on(os: Os, slow: Duration, patience: Duration) -> (Arc<Vm>, Arc<FakeDriver>) {
    let (engine, fake) = engine::tests::engine(slow, patience);
    let vm = Vm::with_client(engine, os, Arc::new(FakeClient::default()));
    (vm, fake)
}

fn running(os: Os) -> (Arc<Vm>, Arc<FakeDriver>) {
    let (vm, fake) = vm_on(os, Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, true);
    (vm, fake)
}

async fn no_block() -> Value {
    json!({})
}

#[tokio::test]
async fn an_interrupted_start_finishes_once_and_the_next_caller_gets_it() {
    // No patience: the first caller is told to come back while setup goes on.
    let (vm, fake) = vm_on(Os::Windows, Duration::from_millis(100), Duration::ZERO);
    match vm.ready_with(no_block).await {
        Err(VmError::Refused { fix, .. }) => assert!(fix.contains("Try again"), "{fix}"),
        other => panic!("expected the come-back answer, got {other:?}"),
    }
    let mut answer = Err(VmError::Unavailable { op: "ready" });
    for _ in 0..100 {
        answer = vm.ready_with(no_block).await;
        if answer.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(answer, Ok(()));
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 1, "one setup for every caller");
    assert_eq!(vm.state(), EngineState::Ready);
}

#[tokio::test]
async fn a_failed_update_rolls_back_to_the_old_client() {
    let (vm, fake) = running(Os::Windows);
    let dir = std::env::temp_dir().join(format!("ducky-vm-rollback-{}", crate::api::uuid4()));
    let old = upgrade::Client { version: "5.4.0".into(), dir: dir.join("podman-5.4.0") };
    upgrade::write_record(&upgrade::record_path(&dir), &upgrade::Record { current: old, rollback: None }).unwrap();
    *fake.pin.lock().unwrap() = Some(("5.5.1".into(), dir.clone()));
    fake.up_bad.lock().unwrap().push("5.5.1".into());
    assert_eq!(vm.ready_with(no_block).await, Ok(()), "work goes on with the old client");
    assert_eq!(upgrade::read_record(&upgrade::record_path(&dir)).unwrap().current.version, "5.4.0");
    assert!(vm.engine().engine_update().contains("kept engine 5.4.0"), "{}", vm.engine().engine_update());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn two_leases_share_one_start_and_closing_one_keeps_the_other() {
    let (vm, fake) = running(Os::Windows);
    assert_eq!(vm.ready_with(no_block).await, Ok(()));
    let day = Duration::from_secs(24 * 3600);
    let a = vm.acquire_lease(&owner(), day).unwrap();
    let b = vm.acquire_lease(&OwnerKey::new("chat-2", "box-2"), day).unwrap();
    assert_ne!(a.generation, b.generation);
    let much_later = || Instant::now() + Duration::from_secs(7200);
    vm.release_lease(&a).unwrap();
    assert!(!vm.engine().stop_if_idle(much_later()), "the second lease keeps the machine up");
    vm.release_lease(&b).unwrap();
    assert!(vm.engine().stop_if_idle(much_later()));
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_abandoned_lease_runs_out_and_the_idle_machine_is_stopped_once() {
    let (vm, fake) = running(Os::Windows);
    assert_eq!(vm.ready_with(no_block).await, Ok(()));
    // `after` counts from now, a little after the engine's own stamps: the "not yet" checks
    // keep a wide margin so a slow test machine never crosses the line (CI WSL took > 1 s).
    let after = |secs: u64| Instant::now() + Duration::from_secs(secs);
    // No lease at all: the idle time (10 minutes) stops it, once.
    assert!(!vm.engine().stop_if_idle(after(540)));
    assert!(vm.engine().stop_if_idle(after(601)));
    assert!(!vm.engine().stop_if_idle(after(1300)), "already stopped");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    // Woken again; its holder takes a 60 s lease and goes away without giving it back.
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(vm.ready_with(no_block).await, Ok(()));
    let lease = vm.acquire_lease(&owner(), Duration::from_secs(60)).unwrap();
    assert!(!vm.engine().stop_if_idle(after(30)), "an active lease keeps the machine");
    assert!(!vm.engine().stop_if_idle(after(60 + 540)), "idle counts from the lease's end");
    assert!(vm.engine().stop_if_idle(after(60 + 602)), "the lease ran out by itself");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 2);
    assert_eq!(vm.release_lease(&lease), Ok(()), "still inside its 60 s on the real clock");
    // A lease that ran out is a stale id for its late holder.
    let gone = vm.acquire_lease(&owner(), Duration::ZERO).unwrap();
    assert_eq!(vm.release_lease(&gone), Err(VmError::NotFound { name: format!("lease {}", gone.generation.0) }));
}

#[test]
fn a_stale_lease_id_is_refused() {
    let (vm, _fake) = running(Os::Linux);
    let lease = vm.acquire_lease(&owner(), Duration::from_secs(60)).unwrap();
    let other = Lease { owner: OwnerKey::new("chat-2", "box-2"), ..lease.clone() };
    assert_eq!(vm.release_lease(&other), Err(VmError::NotOwner));
    assert_eq!(vm.release_lease(&lease), Ok(()));
    assert_eq!(vm.release_lease(&lease), Err(VmError::NotFound { name: format!("lease {}", lease.generation.0) }));
}

#[test]
fn a_cold_inventory_leaves_a_stopped_machine_stopped() {
    let (vm, fake) = vm_on(Os::Windows, Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, false);
    let shared: Box<dyn Engine> = Box::new(Arc::clone(&vm));
    assert_eq!(shared.inventory().unwrap().state, EngineState::Sleeping);
    assert_eq!(shared.state(), EngineState::Sleeping);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);
    assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 0, "no podman call");
    assert!(matches!(shared.run(&OperationKey("x".into()), &owner(), &job()), Err(VmError::BadRequest { .. })), "echo is not a VM job");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "a refused job starts nothing");
}

#[tokio::test]
async fn a_lima_vms_host_block_runs_on_every_ready() {
    // The Mac's and Linux's Lima VM alike.
    for os in [Os::MacOs, Os::Linux] {
        let (vm, _fake) = running(os);
        let applied = Arc::new(AtomicU32::new(0));
        for _ in 0..2 {
            let applied = Arc::clone(&applied);
            let block = || async move {
                applied.fetch_add(1, Ordering::SeqCst);
                json!({"host_blocked": true, "host_block": "the gateway and 2 of this computer's own addresses are rejected"})
            };
            assert_eq!(vm.ready_with(block).await, Ok(()), "{os:?}");
        }
        assert_eq!(applied.load(Ordering::SeqCst), 2, "{os:?}");
        assert_eq!(vm.status_from(json!({"state": "ready"}))["host_blocked"], true, "{os:?}");
    }

    // Windows never runs the Lima block.
    let (win, _fake) = running(Os::Windows);
    let ran = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&ran);
    assert_eq!(win.ready_with(|| async move { counted.fetch_add(1, Ordering::SeqCst); json!({}) }).await, Ok(()));
    assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[test]
fn the_status_carries_the_machines_safety_flags() {
    let (vm, _fake) = running(Os::Windows);
    vm.record_safety(&json!({
        "ok": true, "machine": "ducky-1", "drives_hidden": true, "host_blocked": false,
        "bridges_ready": true, "bridges_why": "",
    }));
    let status = vm.status_from(json!({"state": "ready", "containers": 0}));
    assert_eq!(status["state"], "ready");
    assert_eq!(status["drives_hidden"], true);
    assert_eq!(status["host_blocked"], false);
    assert_eq!(status["bridges_ready"], true);
    assert_eq!(status["bridges_why"], "");
    assert!(status.get("machine").is_none(), "only the safety flags ride along");

    let (mac, _fake) = running(Os::MacOs);
    mac.record_safety(&json!({"host_blocked": false, "host_block": "the Mac's addresses are not blocked from the VM: ifconfig failed"}));
    let status = mac.status_from(json!({"state": "ready"}));
    assert_eq!(status["host_blocked"], false);
    assert!(status["host_block"].as_str().unwrap().contains("not blocked"));
}

#[test]
fn two_machines_share_no_safety_flag_no_caps_and_no_folder() {
    let own = Machine::own("chat-a").unwrap();
    let of = |which: &Machine| Vm::new(which.clone(), engine::tests::engine(Duration::ZERO, Duration::ZERO).0);
    let (shared, mine) = (of(&Machine::Shared), of(&own));
    assert_eq!((shared.paths(), mine.paths()), (engine::Paths::this_ducky(), engine::Paths::of(&own)));
    // One that can't be closed says nothing about the other.
    shared.record_safety(&json!({"host_blocked": true}));
    mine.record_safety(&json!({"host_blocked": false, "host_block": "0 of 8 rules are loaded"}));
    assert_eq!(shared.safety.lock().unwrap().get("host_blocked"), Some(&json!(true)));
    assert!(matches!(mine.host_gate(), Err(VmError::Refused { reason, .. }) if reason.contains("0 of 8 rules")));
    // Both count their starts from zero: the same boot key, another machine.
    assert_eq!(shared.boot_key(), mine.boot_key());
    let facts = |cgroupfs| CapsFacts { host: Host::Windows, cgroup_v2: true, slice_took_memory_max: false, cgroupfs: Some(cgroupfs), rootless: Some(true) };
    assert_eq!(shared.caps_cache.get_or_decide(&shared.boot_key(), || facts(false)), CapsLevel::Total);
    assert_eq!(mine.caps_cache.get_or_decide(&mine.boot_key(), || facts(true)), CapsLevel::Watched);
    // An id no folder can have is never a machine of its own, whatever is on the disk.
    assert_eq!((machine_of(""), machine_of("../x")), (Machine::Shared, Machine::Shared));
}

#[test]
fn a_chats_own_machine_is_made_by_its_first_job() {
    // Set-up takes longer than a caller's patience, and the machine is not there yet.
    let with = |which: Machine| {
        let (engine, fake) = engine::tests::engine(Duration::from_millis(300), Duration::from_millis(30));
        let mut vm = Vm::with_client(engine, Os::Windows, Arc::new(FakeClient::default()));
        Arc::get_mut(&mut vm).unwrap().which = which;
        (vm, fake)
    };
    let version = |vm: &Arc<Vm>| vm.run(&OperationKey("first".into()), &owner(), &podman_job(&["version"])).map(|ran| ran.exit_code);

    // The shared one is set up by the person: images say so, and no listing sets it up.
    let (shared, fake) = with(Machine::Shared);
    assert_eq!((shared.state(), run_image::availability(Some(&shared)).0), (EngineState::Absent, false));
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);

    // A chat's own one is ready to be asked. Looking at it makes nothing.
    let (own, fake) = with(Machine::own("chat-a").unwrap());
    assert_eq!((own.engine().state(), own.state()), (EngineState::Absent, EngineState::Sleeping));
    assert_eq!(own.inventory().unwrap().state, EngineState::Sleeping);
    assert_eq!(run_image::availability(Some(&own)), (true, String::new()));
    assert!(matches!(own.run_awake(&OperationKey("list".into()), &owner(), &podman_job(&["ps"])), Err(VmError::Refused { reason, .. }) if reason.contains("asleep")));
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);
    // The first job makes it, waits for it and runs.
    assert_eq!(version(&own), Ok(0));
    assert_eq!((fake.set_up.load(Ordering::SeqCst), own.state()), (1, EngineState::Ready));
}

#[tokio::test]
async fn a_machine_that_can_dial_the_pc_is_not_ready() {
    for os in [Os::Windows, Os::MacOs, Os::Linux] {
        let (vm, _fake) = running(os);
        assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()), "no answer yet and nobody to ask: as before");
        vm.record_safety(&json!({"host_blocked": false, "host_block": "the PC's addresses are not blocked from the VM: 0 of 8 rules are loaded"}));
        let shared: Box<dyn Engine> = Box::new(Arc::clone(&vm));
        for refused in [vm.host_gate(), vm.wake_for_job(&Cancel::default()), shared.run(&OperationKey("gate".into()), &owner(), &podman_job(&["version"])).map(|_| ())] {
            match refused {
                Err(VmError::Refused { reason, .. }) => assert!(reason.contains("not ready") && reason.contains("0 of 8 rules"), "{reason}"),
                other => panic!("{os:?}: a job ran in a machine that can dial the PC: {other:?}"),
            }
        }
        vm.record_safety(&json!({"host_blocked": true}));
        assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()));
    }
    // Windows, left running by an earlier run: asked once, and its answer decides.
    let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, true);
    let mut vm = Vm::with_client(engine, Os::Windows, Arc::new(FakeClient::default()));
    Arc::get_mut(&mut vm).unwrap().reblock = Some(Box::new(|| json!({"host_blocked": false, "host_block": "nft said no"})));
    assert!(matches!(vm.wake_for_job(&Cancel::default()), Err(VmError::Refused { reason, .. }) if reason.contains("nft said no")));
    assert!(matches!(vm.ready_with(no_block).await, Err(VmError::Refused { .. })));
}

#[tokio::test]
async fn the_first_job_after_a_start_may_come_from_inside_a_runtime() {
    // The tab's log of one container is read in an async call. As the first job of this run it
    // asks for the block, which makes a runtime of its own: here that panicked.
    let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, true);
    let mut vm = Vm::with_client(engine, Os::Windows, Arc::new(FakeClient::default()));
    Arc::get_mut(&mut vm).unwrap().reblock = Some(Box::new(|| engine::block_limited(Duration::from_secs(5), async { json!({"host_blocked": true}) }).unwrap()));
    assert_eq!(vm.host_gate(), Ok(()));
    assert_eq!(vm.safety.lock().unwrap().get("host_blocked"), Some(&json!(true)));
    assert_eq!(on_plain_thread(|| panic!("the work panicked")), None::<()>);
}

#[test]
fn linux_runs_its_container_jobs_in_its_vm_once_the_pc_is_blocked() {
    let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, true);
    let client = Arc::new(FakeClient::default());
    let vm = Vm::with_client(engine, Os::Linux, client.clone());
    vm.record_safety(&json!({"host_blocked": true, "host_block": "the gateway 192.168.5.2 and 3 of this computer's own addresses are rejected"}));
    assert_eq!(vm.host_gate(), Ok(()));
    assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()));
    // A job goes to the VM's client (`limactl shell <machine> podman`), not refused up front.
    let shared: Box<dyn Engine> = Box::new(Arc::clone(&vm));
    let ran = shared.run(&OperationKey("linux-run".into()), &owner(), &podman_job(&["run", "--rm", "alpine", "true"])).unwrap();
    assert_eq!(ran.exit_code, 0);
    assert_eq!(*client.calls.lock().unwrap(), [["run", "--rm", "alpine", "true"]]);
    // The status is the machine's own, with its safety flags; no override.
    let status = vm.status_from(json!({"state": "ready", "containers": 0}));
    assert_eq!((status["state"].clone(), status["host_blocked"].clone()), (json!("ready"), json!(true)));
    assert!(status.get("reason").is_none() && status.get("fix").is_none());
    // A PC without KVM: the engine's own refusal, read as virtualization off by the walls level.
    let req = req_from(Some(EngineState::Refused { reason: kvm::KVM_MISSING.into(), fix: kvm::KVM_MISSING_FIX.into() }));
    assert!(!req.holds() && !req.virtualization, "{req:?}");
    let req = req_from(Some(EngineState::Refused { reason: kvm::KVM_NO_ACCESS.into(), fix: kvm::KVM_NO_ACCESS_FIX.into() }));
    assert!(!req.holds() && req.virtualization, "group access is not the firmware: {req:?}");
}

// ---- the box starter

const SYSTEMD_ROOTLESS: &str = r#"{"host":{"cgroupManager":"systemd","cgroupVersion":"v2","security":{"rootless":true}}}"#;

/// Podman that has the box image, no box yet, and answers `info` with `info`.
struct Podman {
    info: String,
    argvs: Mutex<Vec<Vec<String>>>,
}

impl Podman {
    fn new(info: &str) -> Podman {
        Podman { info: info.into(), argvs: Mutex::new(Vec::new()) }
    }
    fn calls(&self, first: &str) -> Vec<Vec<String>> {
        self.argvs.lock().unwrap().iter().filter(|a| a.first().map(String::as_str) == Some(first)).cloned().collect()
    }
}

impl Commands for Podman {
    fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        assert_eq!(job.program, "podman");
        self.argvs.lock().unwrap().push(job.args.clone());
        let missing = job.args.starts_with(&["container".to_string(), "inspect".to_string()]);
        let stdout = if job.args.first().map(String::as_str) == Some("info") { self.info.clone().into_bytes() } else { Vec::new() };
        Ok(JobResult { exit_code: if missing { 1 } else { 0 }, stdout, stderr: Vec::new() })
    }
}

fn inputs(row: BudgetRow, boot: &str) -> BoxInputs {
    BoxInputs {
        row,
        pc_mb: 32 * 1024,
        threads: 16,
        git: vec![mounts::Mount { source: "/c/repo/.git".into(), guest: "/repo-git/0".into(), read_only: true }],
        host: Host::Windows,
        boot: boot.into(),
        os: os_for(""),
    }
}

// ---- runtimes installed inside a box

fn ready_box() -> Result<BoxReady, String> {
    Ok(BoxReady::Ready("ducky-c1".into()))
}

/// In a sandbox whose projects ask for no version.
fn setup_in_box_with(engine: Option<&dyn Commands>, conv_id: &str, packages_kind: &str, runtime: &str, start: impl FnOnce() -> Result<BoxReady, String>) -> Result<Value, String> {
    setup_in_box_at(engine, conv_id, Path::new("no-sandbox-here"), packages_kind, runtime, start)
}

#[test]
fn a_language_without_a_build_starts_no_box_and_names_its_image() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "ruby", || panic!("no box for that")).unwrap();
    assert_eq!(answer["ok"], false, "{answer}");
    assert!(client.calls.lock().unwrap().is_empty());
    assert_eq!(answer["image"], "ruby:3");
    let go = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "go", ready_box).unwrap();
    assert_eq!((&go["ok"], go["version"].is_string()), (&serde_json::json!(true), true), "{go}");
    assert_eq!(client.calls.lock().unwrap()[0][..5], ["exec", "-u", "0", "ducky-c1", "sh"]);
}

#[test]
fn setup_in_a_box_runs_the_package_install() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "dnf", "python", ready_box).unwrap();
    assert_eq!(answer["packages"], serde_json::json!(["python3", "python3-pip"]));
    assert_eq!(answer["in_box"], true);
    assert!(answer.get("note").is_none(), "Fedora runs glibc programs");
    assert_eq!(*client.calls.lock().unwrap(), [["exec", "-u", "0", "ducky-c1", "dnf", "install", "-y", "python3", "python3-pip"]]);

    // A box still setting up answers so and installs nothing.
    let starting = setup_in_box_with(Some(vm.as_ref()), "c1", "dnf", "python", || Ok(BoxReady::SettingUp));
    assert_eq!(starting, Err(shell::SETTING_UP.to_string()));
    assert_eq!(client.calls.lock().unwrap().len(), 1);
}

#[test]
fn node_on_alpine_installs_with_apk_and_says_glibc_programs_wont_run() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apk", "node", ready_box).unwrap();
    assert_eq!(*client.calls.lock().unwrap(), [["exec", "-u", "0", "ducky-c1", "apk", "add", "--no-cache", "nodejs", "npm"]]);
    assert_eq!(answer["note"], shell::ALPINE_NOTE);
}

#[test]
fn setup_of_git_in_a_box_runs_nothing() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "git", ready_box).unwrap();
    assert_eq!(answer["note"], "already in the box");
    assert!(client.calls.lock().unwrap().is_empty());
}

#[test]
fn setup_of_uv_in_a_box_says_use_pip() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let started = std::cell::Cell::new(false);
    let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "uv", || {
        started.set(true);
        ready_box()
    });
    assert_eq!(answer, Err(shell::USE_PIP.to_string()));
    assert!(!started.get(), "a refusal starts no box");
    assert!(client.calls.lock().unwrap().is_empty());
}

#[test]
fn a_failed_install_names_the_last_line() {
    let (vm, _fake, client) = with_fake_client((true, true));
    *client.fail.lock().unwrap() = Some("exec".into());
    let failed = setup_in_box_with(Some(vm.as_ref()), "c1", "apk", "node", ready_box);
    // The fake prints its arguments as its one line of output.
    assert_eq!(failed, Err("exec -u 0 ducky-c1 apk add --no-cache nodejs npm".to_string()));
    // Never replayed: the same request runs again.
    let _ = setup_in_box_with(Some(vm.as_ref()), "c1", "apk", "node", ready_box);
    assert_eq!(client.calls.lock().unwrap().len(), 2);
}

#[test]
fn a_sandbox_set_to_ubuntu_gets_an_ubuntu_box_spec() {
    let ubuntu = BoxInputs { os: os_for("ubuntu"), ..inputs(AUTOMATIC, "b1") };
    assert_eq!(box_spec_for("c1", Path::new("/sbx"), &ubuntu, CapsLevel::Total).os.id, "ubuntu");
    // No choice, or an id this Ducky doesn't know: debian, never an error.
    assert_eq!(box_spec_for("c1", Path::new("/sbx"), &inputs(AUTOMATIC, "b1"), CapsLevel::Total).os.id, "debian");
    assert_eq!(os_for("no-such-linux").id, "debian");
}

#[test]
fn a_sandbox_set_to_linux_has_a_box_on_a_pc_with_native_walls() {
    // `level_for(chat)` answers Vm for a sandbox that chose Linux, whatever the PC's walls.
    let sandbox = Path::new("C:/ducky/sandboxes/c1");
    let found = box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-c1".into())), Some(windows_podman()));
    assert_eq!(found.unwrap().map(|b| b.container), Some("ducky-c1".to_string()));
}

#[test]
fn a_sandbox_with_no_choice_has_no_box_on_a_pc_with_native_walls() {
    // No choice: `level_for(chat)` is the PC's level, here native walls.
    let found = box_from(&Level::Native("bubblewrap"), Path::new("C:/ducky/sandboxes/c1"), Ok(BoxReady::Ready("ducky-c1".into())), Some(windows_podman()));
    assert_eq!(found, Ok(None));
}

const SIX_GB_THREE_CORES: BudgetRow = BudgetRow { memory_gb: 6.0, cores: 3 };
const AUTOMATIC: BudgetRow = BudgetRow { memory_gb: 0.0, cores: 0 };

#[test]
fn a_new_container_gets_this_pcs_own_words_first_and_once() {
    let words = |text: &str| text.split(' ').map(String::from).collect::<Vec<_>>();
    let (certs, proxy) = (words("--volume=/c:/c:ro --env=SSL_CERT_FILE=/c"), words("--http-proxy=false"));
    let with = |text: &str| with_house_flags(&words(text), &certs, &proxy).join(" ");
    assert_eq!(with("run --name a -e X img"), "run --http-proxy=false --volume=/c:/c:ro --env=SSL_CERT_FILE=/c --name a -e X img");
    assert_eq!(with("container create img"), "container create --http-proxy=false --volume=/c:/c:ro --env=SSL_CERT_FILE=/c img");
    // A box names them itself, so that a change makes it again: never the same mount twice.
    assert_eq!(with("run --volume=/c:/c:ro --env=SSL_CERT_FILE=/c img"), "run --http-proxy=false --volume=/c:/c:ro --env=SSL_CERT_FILE=/c img");
    for other in ["ps -a", "container inspect a", "rm -f a", "machine ssh m run"] {
        assert_eq!(with(other), other);
    }
    assert_eq!(with_house_flags(&words("run img"), &[], &[]), words("run img"), "nothing is on: as before");
}

#[test]
fn work_of_its_own_thread_runs_inside_a_runtime_too() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    assert_eq!(rt.block_on(async { on_own_thread(async { tokio::time::sleep(Duration::from_millis(1)).await; 7 }) }), Some(7));
}

#[test]
fn start_box_builds_the_spec_from_the_budget_and_git_mounts() {
    let sandbox = Path::new("/sbx");
    let auto = box_spec_for("chat-1", sandbox, &inputs(AUTOMATIC, "b1"), CapsLevel::Total);
    assert_eq!((auto.memory_mb, auto.cpus), (8192, 8.0), "a quarter of 32 GB, half of 16 threads");
    assert_eq!(auto.git, ["/c/repo/.git:/repo-git/0:ro"]);

    let podman = Podman::new(SYSTEMD_ROOTLESS);
    let started = start_box_with(Some(&podman), &CapsCache::default(), "chat-1", sandbox, &inputs(SIX_GB_THREE_CORES, "b1"));
    assert_eq!(started, Ok(BoxReady::Ready("ducky-chat-1".into())));
    let made = podman.calls("run");
    assert_eq!(made.len(), 1, "{:?}", podman.argvs.lock().unwrap());
    let run = &made[0];
    for want in ["--memory=6144m", "--cpus=3", "/c/repo/.git:/repo-git/0:ro", "ducky-chat-1"] {
        assert!(run.iter().any(|a| a == want), "{want} missing from {run:?}");
    }
}

#[test]
fn an_image_run_is_capped_once_the_machine_is_up_with_no_box_started() {
    use super::run_image::{run_args, Caps};
    // No box was ever started: the level is decided from the machine itself, once per boot.
    let (podman, cache) = (Podman::new(SYSTEMD_ROOTLESS), CapsCache::default());
    let level = decide_caps_with(&podman, &cache, "b1", Host::Windows);
    assert_eq!((level, decide_caps_with(&podman, &cache, "b1", Host::Windows)), (CapsLevel::Total, CapsLevel::Total));
    assert_eq!(podman.calls("info").len(), 1);
    let args = run_args("ducky-c1-run-1", "c1", Caps { level, memory_mb: 1024, cpus: 2.0 }, Path::new("/sbx/work"), "busybox@sha256:0", "true");
    assert!(args.contains(&"--memory=1024m".to_string()), "the budget's cap is passed: {args:?}");
    // The two callers read the machine's level, never the monitor's start value.
    let source = crate::sandbox::SOURCE;
    let run = &source[source.find("fn image_run_now(").expect("image_run_now")..];
    assert!(run[..run.find("\n}\n").unwrap()].contains("level: vm::caps_for_run(conv_id)"));
    // A machine whose Podman can't hold a cap stays watched: no flag, Ducky's watchdog holds it.
    let silent = Podman::new("");
    assert_eq!(decide_caps_with(&silent, &CapsCache::default(), "b1", Host::Windows), CapsLevel::Watched);
}

#[test]
fn no_engine_names_the_fix() {
    let started = start_box_with(None, &CapsCache::default(), "chat-1", Path::new("/sbx"), &inputs(AUTOMATIC, "b1"));
    assert_eq!(started, Err(NO_ENGINE.to_string()));
    assert!(NO_ENGINE.contains("Set it up"), "the refusal names the fix");
}

#[test]
fn the_caps_level_is_probed_once_per_boot() {
    let podman = Podman::new(SYSTEMD_ROOTLESS);
    let cache = CapsCache::default();
    for boot in ["b1", "b1", "b2"] {
        start_box_with(Some(&podman), &cache, "chat-1", Path::new("/sbx"), &inputs(AUTOMATIC, boot)).unwrap();
    }
    assert_eq!(podman.calls("info").len(), 2, "one probe per boot");

    // An unreadable probe is Watched: no caps flags, the watchdog holds them.
    let silent = Podman::new("");
    start_box_with(Some(&silent), &CapsCache::default(), "chat-1", Path::new("/sbx"), &inputs(AUTOMATIC, "b1")).unwrap();
    assert!(!silent.calls("run")[0].iter().any(|a| a.starts_with("--memory")));
}

// ---- the box lookup for apps and MCP servers

use crate::sandbox::walls::level::Level;

fn windows_podman() -> engine::EngineCmd {
    engine::EngineCmd {
        program: "C:/ducky/tools/podman/usr/bin/podman.exe".into(),
        first_args: Vec::new(),
        env: vec![("CONTAINER_CONNECTION".into(), "uefn-ducky-1".into()), ("XDG_CONFIG_HOME".into(), "C:/ducky/vm/podman/home".into())],
    }
}

#[test]
fn a_folder_outside_any_sandbox_has_no_box() {
    assert_eq!(box_for(&std::env::temp_dir().join("ducky-not-a-sandbox")), None);
}

#[test]
fn native_walls_have_no_box() {
    let ready = || Ok(BoxReady::Ready("ducky-chat-1".into()));
    for level in [Level::Native("bubblewrap"), Level::Missing("no walls".into()), Level::Off] {
        assert_eq!(box_from(&level, Path::new("/sbx/chat-1"), ready(), Some(windows_podman())), Ok(None), "{level:?}");
    }
}

#[test]
fn a_ready_box_maps_the_sandbox_folder_to_slash_sandbox() {
    let sandbox = Path::new("C:/ducky/sandboxes/chat-1");
    let found = box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-chat-1".into())), Some(windows_podman()));
    assert_eq!(
        found.unwrap(),
        Some(apps::VmBox {
            podman: "C:/ducky/tools/podman/usr/bin/podman.exe".into(),
            podman_args: Vec::new(),
            podman_env: [windows_podman().env.clone(), system_basics(&windows_podman().env, |name| std::env::var(name).ok())].concat(),
            container: "ducky-chat-1".into(),
            host_root: sandbox.to_path_buf(),
            box_root: "/sandbox".into(),
        })
    );
    // Not ready, failed or no engine: no box, so the run is refused, and each says why.
    assert_eq!(box_from(&Level::Vm, sandbox, Ok(BoxReady::SettingUp), Some(windows_podman())), Err(shell::SETTING_UP.to_string()));
    assert_eq!(box_from(&Level::Vm, sandbox, Err("no space left".into()), Some(windows_podman())), Err("no space left".to_string()));
    assert_eq!(box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-chat-1".into())), None), Err(NO_ENGINE.to_string()));
    // macOS: the box's podman is `limactl shell <machine> podman`, with what limactl needs.
    let lima = engine::EngineCmd { program: "limactl".into(), first_args: vec!["shell".into(), "ducky".into(), "podman".into()], env: vec![("LIMA_HOME".into(), "/Users/r/.ducky-lima".into())] };
    let mac = box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-chat-1".into())), Some(lima)).unwrap().expect("a Mac box");
    assert_eq!(mac.podman_args, ["shell", "ducky", "podman"]);
    assert!(mac.podman_env.iter().any(|(k, v)| k == "PATH" && v.split(':').any(|d| d == "/usr/bin")), "ssh is found: {:?}", mac.podman_env);
    assert!(mac.podman_env.contains(&("LIMA_HOME".to_string(), "/Users/r/.ducky-lima".to_string())));
    let run = apps::podman(&mac, &["exec".to_string(), "ducky-chat-1".to_string(), "true".to_string()]);
    let args: Vec<String> = run.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    assert_eq!(args, ["shell", "ducky", "podman", "exec", "ducky-chat-1", "true"]);
    assert_eq!(lima_basics(Path::new("/Users/r/.ducky-lima"))[1], ("HOME".to_string(), "/Users/r".to_string()));
}

#[test]
fn a_box_call_keeps_what_windows_needs_to_reach_the_machine() {
    let pc = |name: &str| match name {
        "SystemRoot" => Some(r"C:\Windows".to_string()),
        "SystemDrive" => Some("C:".to_string()),
        _ => None,
    };
    let env = windows_podman().env;
    assert_eq!(system_basics(&env, pc), [("SystemRoot".to_string(), r"C:\Windows".to_string()), ("SystemDrive".to_string(), "C:".to_string())]);
    // Already set (any case) is kept as is; a PC without them (macOS, Linux) adds nothing.
    assert_eq!(system_basics(&[("SYSTEMROOT".into(), r"D:\Win".into())], pc), [("SystemDrive".to_string(), "C:".to_string())]);
    assert!(system_basics(&env, |_| None).is_empty());
    // The cleared box command carries them: podman.exe dials its machine's socket.
    let found = box_from(&Level::Vm, Path::new("C:/ducky/sandboxes/chat-1"), Ok(BoxReady::Ready("ducky-chat-1".into())), Some(windows_podman())).unwrap().unwrap();
    let run = apps::podman(&found, &["exec".to_string()]);
    let envs: Vec<(String, Option<String>)> = run.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
    if let Ok(root) = std::env::var("SystemRoot") {
        assert!(envs.contains(&("SystemRoot".to_string(), Some(root))), "{envs:?}");
    }
    assert!(envs.contains(&("CONTAINER_CONNECTION".to_string(), Some("uefn-ducky-1".to_string()))));
}

#[test]
fn an_inventory_listing_never_restarts_the_idle_time() {
    let (vm, fake) = running(Os::Windows);
    assert_eq!(vm.ready_blocking(), Ok(()));
    let used = Instant::now();
    // A minute-by-minute tab read, after the last real use.
    std::thread::sleep(Duration::from_millis(1200));
    let listings = [&crate::sandbox::rows::PS_ALL[..], &["image", "ls", "--format", "json"][..], &crate::sandbox::storage::VOLUME_SIZES[..]];
    for (n, args) in listings.into_iter().enumerate() {
        let listed = vm.run(&OperationKey(format!("inventory-ps-{n}")), &owner(), &podman_job(args)).unwrap();
        assert_eq!(listed.exit_code, 0);
    }
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    assert!(vm.engine().stop_if_idle(used + Duration::from_millis(600_500)), "the idle time counts from the last use, not the listing");
    // A real job still counts.
    *fake.state.lock().unwrap() = (true, true);
    assert_eq!(vm.ready_blocking(), Ok(()));
    let used = Instant::now();
    std::thread::sleep(Duration::from_millis(1200));
    vm.run(&OperationKey("real-1".into()), &owner(), &podman_job(&["version"])).unwrap();
    assert!(!vm.engine().stop_if_idle(used + Duration::from_millis(600_500)));
    assert!(!is_listing(&podman_job(&["run", "-d", "alpine"])) && !is_listing(&JobSpec { program: "service".into(), ..podman_job(&["ps"]) }));
}

// ---- the walls level's VM check

#[test]
fn a_pc_that_never_set_up_the_vm_is_not_ready() {
    let req = req_from(None);
    assert!(!req.holds());
    assert!(req.virtualization, "unknown is not off: the fix names the install, not the firmware");
    assert!(!req_from(Some(EngineState::Absent)).holds());
    assert!(!req_from(Some(EngineState::Stale)).holds());
    let no_vt = req_from(Some(EngineState::Refused { reason: "Virtualization is off".into(), fix: "f".into() }));
    assert!(!no_vt.virtualization && !no_vt.holds());
    assert!(req_from(Some(EngineState::Refused { reason: "WSL 2 is missing".into(), fix: "f".into() })).virtualization);
}

#[test]
fn the_level_check_never_wakes_a_sleeping_machine() {
    let (vm, fake) = vm_on(Os::Windows, Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = (true, false);
    let req = req_from(Some(vm.state()));
    assert!(req.holds(), "set up and asleep counts as ready: {req:?}");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);
    assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 0);
    assert_eq!(vm.state(), EngineState::Sleeping);
}

// ---- jobs through the engine's podman client

#[derive(Default)]
struct FakeClient {
    calls: Mutex<Vec<Vec<String>>>,
    /// A first argument that exits 1.
    fail: Mutex<Option<String>>,
    /// Run until cancelled (or the timeout).
    hang: std::sync::atomic::AtomicBool,
    /// A first argument that takes this long; a cancel ends it early (counted in `cut`).
    slow: Mutex<Option<(String, Duration)>>,
    cut: AtomicU32,
    clusters: AtomicU32,
    transfers: Mutex<Vec<Vec<String>>>,
}

impl Client for FakeClient {
    fn run(&self, args: &[String], _env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult> {
        self.calls.lock().unwrap().push(args.to_vec());
        if self.hang.load(Ordering::SeqCst) {
            let until = Instant::now() + timeout;
            while Instant::now() < until {
                if let Some(reason) = cancel.reason() {
                    return Err(VmError::Cancelled(reason));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            return Err(VmError::TimedOut { after: timeout });
        }
        let slow = self.slow.lock().unwrap().clone().filter(|(first, _)| args.first() == Some(first));
        if let Some((_, takes)) = slow {
            let until = Instant::now() + takes;
            while Instant::now() < until {
                if let Some(reason) = cancel.reason() {
                    self.cut.fetch_add(1, Ordering::SeqCst);
                    return Err(VmError::Cancelled(reason));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let failed = self.fail.lock().unwrap().as_deref() == args.first().map(String::as_str);
        // A listing of ids (`ps -q`) lists nothing here but a box image build's own builder;
        // `wait` prints the exit code; every other command echoes itself.
        let listing = args.first().map(String::as_str) == Some("ps") && args.iter().any(|a| a == "-q");
        let stdout = match args.first().map(String::as_str) {
            Some("wait") => b"0\n".to_vec(),
            _ if listing && args.iter().any(|a| a.starts_with("label=ducky.build=")) => b"c0ffee\n".to_vec(),
            _ if listing => Vec::new(),
            _ => args.join(" ").into_bytes(),
        };
        Ok(JobResult { exit_code: i32::from(failed), stdout, stderr: Vec::new() })
    }

    fn start_cluster(&self, owner: &OwnerKey) -> Value {
        self.clusters.fetch_add(1, Ordering::SeqCst);
        if self.fail.lock().unwrap().as_deref() == Some("cluster-start") {
            return json!({"ok": false, "refused": true, "error": "2 clusters are already running."});
        }
        json!({"ok": true, "cluster": format!("ducky-{}", owner.sandbox), "state": "running"})
    }

    fn transfer(&self, _owner: &OwnerKey, args: &[String], cancel: &AtomicBool) -> Result<Value, String> {
        self.transfers.lock().unwrap().push(args.to_vec());
        if self.hang.load(Ordering::SeqCst) {
            let began = Instant::now();
            while !cancel.load(Ordering::SeqCst) {
                assert!(began.elapsed() < Duration::from_secs(30), "nobody cancelled it in 30 s");
                std::thread::sleep(Duration::from_millis(5));
            }
            return Err("the transfer stopped".into());
        }
        if self.fail.lock().unwrap().as_deref() == Some("transfer") {
            return Err("That archive is bigger than the disk has room for.".into());
        }
        Ok(json!({"ok": true, "image": "ducky-ab12/web"}))
    }
}

fn with_fake_client(machine: (bool, bool)) -> (Arc<Vm>, Arc<FakeDriver>, Arc<FakeClient>) {
    let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
    *fake.state.lock().unwrap() = machine;
    let client = Arc::new(FakeClient::default());
    (Vm::with_client(engine, Os::Windows, client.clone()), fake, client)
}

/// A stopped machine that takes `wake` to start; the engine's own patience is 30 ms.
fn asleep(wake: Duration) -> (Arc<Vm>, Arc<FakeDriver>, Arc<FakeClient>) {
    let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_millis(30));
    *fake.state.lock().unwrap() = (true, false);
    *fake.slow_power.lock().unwrap() = wake;
    let client = Arc::new(FakeClient::default());
    (Vm::with_client(engine, Os::Windows, client.clone()), fake, client)
}

// ---- a job's variables on their way into the Lima VM

fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

const CREATE: [&str; 5] = ["container", "create", "-e", "POSTGRES_PASSWORD", "postgres:17"];

fn call(os: Os, env: &[(String, String)]) -> (std::process::Command, Option<Vec<u8>>) {
    client_call(os, &engine::Paths::this_ducky(), "ducky-1", &CREATE.map(String::from), env).unwrap()
}

fn words(cmd: &std::process::Command) -> Vec<String> {
    cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
}

#[test]
fn a_lima_run_gets_its_variables_over_stdin() {
    let env = vars(&[("POSTGRES_PASSWORD", "hunter2"), ("MODE", "test")]);
    for os in [Os::Linux, Os::MacOs] {
        let (cmd, stdin) = call(os, &env);
        let args = words(&cmd);
        assert_eq!(args[..6], ["shell", "ducky-1", "sh", "-c", GUEST_VARS_SCRIPT, "ducky"], "{os:?}");
        assert_eq!(args[6..], CREATE, "{os:?}: Podman's own arguments are unchanged");
        assert_eq!(String::from_utf8(stdin.unwrap()).unwrap(), "export POSTGRES_PASSWORD='hunter2'\nexport MODE='test'\nexec \"$@\" </dev/null\n", "{os:?}");
        // Without variables the call is what it always was.
        let (plain, none) = call(os, &[]);
        assert_eq!(words(&plain)[..3], ["shell", "ducky-1", "podman"], "{os:?}");
        assert!(none.is_none());
    }
    // Windows' client runs on the PC: its environment, as before.
    let (cmd, stdin) = call(Os::Windows, &env);
    assert_eq!((words(&cmd), stdin), (CREATE.map(String::from).to_vec(), None));
    assert!(cmd.get_envs().any(|(k, v)| k == "POSTGRES_PASSWORD" && v.is_some_and(|v| v == "hunter2")));
}

#[test]
fn no_value_stands_in_the_arguments() {
    let env = vars(&[("POSTGRES_PASSWORD", "canary-7731")]);
    for os in [Os::Linux, Os::MacOs, Os::Windows] {
        assert!(!words(&call(os, &env).0).iter().any(|a| a.contains("canary-7731")), "{os:?}");
    }
    // Nor in limactl's environment, where it did nothing.
    assert!(!call(Os::Linux, &env).0.get_envs().any(|(k, _)| k == "POSTGRES_PASSWORD"));
    for refused in ["PATH", "a b"] {
        let why = guest_vars(&vars(&[(refused, "canary-7731")])).unwrap_err().to_string();
        assert!(why.contains(refused) && !why.contains("canary-7731"), "{why}");
    }
}

#[test]
fn a_name_that_steers_windows_podman_is_refused() {
    let ask = |name: &str| client_call(Os::Windows, &engine::Paths::this_ducky(), "ducky-1", &CREATE.map(String::from), &vars(&[("MODE", "test"), (name, "canary-7731")]));
    for name in ["PATH", "Path", "CONTAINER_HOST", "containers_conf", "REGISTRY_AUTH_FILE", "UserProfile", "APPDATA", "LOCALAPPDATA", "SYSTEMROOT", "TEMP", "TMP"] {
        let why = ask(name).map(|_| ()).unwrap_err().to_string();
        assert!(why.contains(name) && !why.contains("canary-7731"), "{why}");
    }
    for name in ["POSTGRES_PASSWORD", "PATHS", "TEMPLATE", "discovery.type"] {
        assert!(ask(name).is_ok(), "{name}");
    }
}

#[test]
fn a_name_with_a_dot_reaches_a_lima_container_as_a_file() {
    let args = ["container", "create", "-e", "MODE", "-e", "discovery.type", "elasticsearch:8"].map(String::from);
    let env = vars(&[("MODE", "test"), ("discovery.type", "single-node")]);
    let (cmd, stdin) = client_call(Os::Linux, &engine::Paths::this_ducky(), "ducky-1", &args, &env).unwrap();
    let given = words(&cmd);
    assert_eq!(given[6..], ["container", "create", "-e", "MODE", "--env-file", DOTTED_FILE, "elasticsearch:8"]);
    assert!(!given.iter().any(|a| a.contains("single-node")));
    assert_eq!(String::from_utf8(stdin.unwrap()).unwrap(), "exec 9<<'DUCKY_VARS'\ndiscovery.type=single-node\nDUCKY_VARS\nexport MODE='test'\nexec \"$@\" </dev/null\n");
    assert!(dotted_vars(&args, &vars(&[("a.b", "one\ntwo")])).is_err());
    for bad in ["$(id).x", "a.b;c", ".x", "1.a", "a b.c"] {
        assert!(!dotted(bad), "{bad}");
    }
}

#[test]
fn a_name_that_steers_podman_is_refused() {
    for name in ["PATH", "HOME", "XDG_RUNTIME_DIR", "LD_PRELOAD", "CONTAINER_HOST", "CONTAINERS_CONF", "CONTAINERS_STORAGE_CONF", "REGISTRY_AUTH_FILE", "BASH_ENV"] {
        assert!(matches!(guest_vars(&vars(&[("MODE", "test"), (name, "x")])), Err(VmError::BadRequest { reason }) if reason.contains(name)), "{name}");
    }
    // A name is shell text in the VM.
    for name in ["A;reboot", "my.var", "$(id)", "1A", "A B", "A\nB", ""] {
        assert!(guest_vars(&vars(&[(name, "x")])).is_err(), "{name:?}");
    }
    for name in ["POSTGRES_PASSWORD", "_x", "PATHS", "HOMEPAGE", "STORAGE_BUCKET", "DOCKER_TAG", "p"] {
        assert!(guest_vars(&vars(&[(name, "x")])).is_ok(), "{name}");
    }
}

#[test]
fn a_value_with_quotes_and_line_breaks_arrives_whole() {
    let hard = "it's \"two\"\nlines $HOME `id` \\ end\n";
    let stdin = guest_vars(&vars(&[("KEY", hard)])).unwrap();
    assert!(String::from_utf8(stdin).unwrap().starts_with("export KEY='it'\\''s \"two\"\nlines $HOME `id` \\ end\n'\n"));
}

/// The guest's script, run here with a fake `podman` that prints its arguments and `KEY`.
#[cfg(unix)]
#[test]
fn the_guest_script_hands_podman_every_variable_or_fails() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("ducky-guest-vars-{}", crate::api::uuid4()));
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("podman");
    std::fs::write(&fake, "#!/bin/sh\nprintf '%s|' \"$@\" \"$KEY\"\ncat\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    #[allow(clippy::disallowed_methods)] // a test's own short program
    let run = |stdin: Vec<u8>| {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", GUEST_VARS_SCRIPT, "ducky", "create", "a b"]).env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default()));
        run_client(cmd, Some(stdin), Duration::from_secs(20), &Cancel::default(), None).unwrap()
    };
    let hard = "it's \"two\"\nlines $HOME `id` \\ end\n";
    let whole = guest_vars(&vars(&[("KEY", hard), ("p", "/bin/false")])).unwrap();
    let out = run(whole.clone());
    assert_eq!((out.exit_code, String::from_utf8(out.stdout).unwrap()), (0, format!("create|a b|{hard}|")));
    // Bigger than a pipe holds.
    let big = "x".repeat(100_000);
    assert_eq!(run(guest_vars(&vars(&[("KEY", &big)])).unwrap()).stdout.len(), "create|a b||".len() + big.len());
    // Cut off after a whole line, or inside a value: Podman never runs.
    let text = String::from_utf8(whole).unwrap();
    for cut in [text.find("exec ").unwrap(), text.find("lines").unwrap(), 0] {
        let out = run(text.as_bytes()[..cut].to_vec());
        assert!(out.exit_code != 0 && out.stdout.is_empty(), "cut at {cut}: {out:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- a build's lines while it runs

type Seen = Arc<Mutex<Vec<(Instant, String)>>>;

/// A build's feed, and each line it handed on with the time it did.
fn watched() -> (Seen, Arc<build::Feed>) {
    let seen = Seen::default();
    let kept = Arc::clone(&seen);
    (seen, build::Feed::new(move |line| kept.lock().unwrap().push((Instant::now(), line.to_string()))))
}

fn texts(seen: &Seen) -> Vec<String> {
    seen.lock().unwrap().iter().map(|(_, line)| line.clone()).collect()
}

/// A program that says `one`, waits about two seconds and says `two`.
#[allow(clippy::disallowed_methods)] // a test's own short program
fn one_then_two() -> std::process::Command {
    let (shell, args) = if cfg!(windows) {
        ("cmd", vec!["/d", "/c", "echo one& ping -n 3 127.0.0.1 >nul& echo two"])
    } else {
        ("sh", vec!["-c", "echo one; sleep 2; echo two"])
    };
    let mut cmd = std::process::Command::new(shell);
    cmd.args(args);
    cmd
}

#[test]
fn a_builds_lines_arrive_before_its_end() {
    let (seen, feed) = watched();
    let out = run_client(one_then_two(), None, Duration::from_secs(60), &Cancel::default(), Some(feed)).unwrap();
    let ended = Instant::now();
    assert_eq!(texts(&seen), ["one", "two"]);
    let first = seen.lock().unwrap()[0].0;
    assert!(ended.duration_since(first) >= Duration::from_millis(500), "the first line came only at the end");
    // The whole text is still the answer.
    assert_eq!(String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>(), ["one", "two"]);
}

#[test]
fn a_split_line_is_joined() {
    let (seen, feed) = watched();
    let live = Live::new(Some(feed));
    live.piece(false, b"STEP 4/9: RUN np");
    live.piece(true, b"a warning\n");
    // Cut inside a word: however long it takes, it waits for the rest.
    live.show_waiting(Instant::now() + LINE_WAIT * 10);
    assert_eq!(texts(&seen), ["a warning"]);
    live.piece(false, b"m ci\r\n");
    assert_eq!(texts(&seen), ["a warning", "STEP 4/9: RUN npm ci"]);
    // A line that pauses at a word's end is shown after the wait, once.
    live.piece(false, b"Downloading... ");
    live.show_waiting(Instant::now());
    assert_eq!(seen.lock().unwrap().len(), 2, "not before the wait");
    live.show_waiting(Instant::now() + LINE_WAIT);
    live.show_waiting(Instant::now() + LINE_WAIT * 2);
    live.piece(false, b"done\n");
    assert_eq!(texts(&seen)[2..], ["Downloading...", "done"]);
}

#[test]
fn a_secret_is_scrubbed_in_a_live_line() {
    let (seen, feed) = watched();
    let live = Arc::new(Live::new(Some(feed)));
    // Cut in two by the pipe, with a pause between the halves.
    live.piece(false, b"ARG TOKEN=hun");
    live.show_waiting(Instant::now() + LINE_WAIT * 10);
    let all = drain(Some(std::io::Cursor::new(b"ter2\n".to_vec())), &live, false).join().unwrap();
    assert_eq!(all, b"ter2\n", "the answer's own text is masked where it is kept");
    let shown = texts(&seen);
    assert!(shown.len() == 1 && shown[0].starts_with("ARG TOKEN=") && !shown[0].contains("hun") && !shown[0].contains("ter2"), "{shown:?}");
    // A cancelled build takes its mask away: a reader that is still going shows nothing more.
    live.stop();
    live.piece(false, b"late\n");
    live.show_waiting(Instant::now() + LINE_WAIT);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn other_calls_feed_nothing() {
    let fed = |args: &[&str]| build_feed(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>(), Some(watched().1)).is_some();
    for other in [&["ps", "-a"][..], &["info"], &["untag", "build", "build"], &["image", "exists", "build"], &["machine", "ssh", "m", "grep 'podman'"], &["machine", "inspect"], &[]] {
        assert!(!fed(other), "{other:?}");
    }
    assert!(fed(&["build", "--isolation=oci", "."]));
    assert!(fed(&["machine", "ssh", "m", "X=1 'podman' 'build' '--isolation=oci' '.'"]));
    // As this PC really starts one, and a build nobody watches.
    let real = build::start(&Machine::Shared, vec!["build".into(), ".".into()]);
    assert!(build_feed(&real, Some(watched().1)).is_some(), "{real:?}");
    assert!(build_feed(&real, None).is_none());
}

#[test]
fn one_job_more_than_the_room_waits_and_none_fails() {
    use std::sync::atomic::AtomicUsize;
    let room = Room::default();
    let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let long = Duration::from_secs(20);
    std::thread::scope(|s| {
        let jobs: Vec<_> = (0..JOBS_AT_ONCE + 1)
            .map(|_| {
                s.spawn(|| {
                    let _place = room.enter(JOBS_AT_ONCE, long, &Cancel::default())?;
                    peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(150));
                    now.fetch_sub(1, Ordering::SeqCst);
                    Ok::<(), VmError>(())
                })
            })
            .collect();
        for job in jobs {
            assert_eq!(job.join().unwrap(), Ok(()), "a job over the cap waits; it never fails");
        }
    });
    let peak = peak.load(Ordering::SeqCst);
    assert!((1..=JOBS_AT_ONCE).contains(&peak), "{peak} ran at once");
    assert_eq!(*room.running.lock().unwrap(), 0, "every place was given back");

    // A full room: the next job waits its time out and is told the VM is busy; a cancelled one stops waiting.
    let full: Vec<_> = (0..JOBS_AT_ONCE).map(|_| room.enter(JOBS_AT_ONCE, long, &Cancel::default()).unwrap()).collect();
    assert!(matches!(room.enter(JOBS_AT_ONCE, Duration::from_millis(50), &Cancel::default()), Err(VmError::Refused { reason, .. }) if reason.contains("busy: 8 jobs")));
    let cancelled = Cancel::default();
    cancelled.set(CancelReason::EngineStopping);
    assert!(matches!(room.enter(JOBS_AT_ONCE, long, &cancelled), Err(VmError::Cancelled(CancelReason::EngineStopping))));
    drop(full);
    assert!(room.enter(JOBS_AT_ONCE, Duration::ZERO, &Cancel::default()).is_ok());

    // A real job goes through the room and gives its place back.
    let (vm, _fake, _client) = with_fake_client((true, true));
    assert_eq!(vm.run(&OperationKey("room-1".into()), &owner(), &podman_job(&["version"])).unwrap().exit_code, 0);
    assert_eq!(*vm.room.running.lock().unwrap(), 0);
}

#[test]
fn a_machine_out_of_processes_is_busy_not_exit_126() {
    let said = |exit_code: i32, stderr: &str| JobResult { exit_code, stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() };
    let pasta = "Error: preparing container 4447c8 for attach: failed to start pasta: fork/exec /usr/bin/pasta: resource temporarily unavailable\n";
    assert!(matches!(no_room(&said(126, pasta)), Some(VmError::Refused { reason, .. }) if reason.contains("busy")));
    assert!(no_room(&said(125, pasta)).is_some());
    // The program's own failure, and its own words, stay the job's answer.
    assert_eq!(no_room(&said(1, pasta)), None);
    assert_eq!(no_room(&said(126, "sh: fork: resource temporarily unavailable\n")), None);
    assert_eq!(no_room(&said(125, "Error: image not known\n")), None);
    assert_eq!(no_room(&said(0, "")), None);
}

#[test]
fn a_job_sent_to_a_sleeping_vm_waits_for_the_wake_and_runs() {
    let (vm, fake, client) = asleep(Duration::from_millis(400));
    // Longer than the engine's patience: it used to answer "Starting the sandbox VM. Try again shortly."
    let ran = vm.run(&OperationKey("wake-1".into()), &owner(), &podman_job(&["version"])).unwrap();
    assert_eq!(ran.exit_code, 0);
    assert_eq!((fake.starts.load(Ordering::SeqCst), client.calls.lock().unwrap().len()), (1, 1));
    // A delete wakes the same way (the image claim's `rmi`).
    let (vm, _fake, _client) = asleep(Duration::from_millis(400));
    assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()));
    // So does work that asks the engine before its job (an image run's image check).
    let (vm, fake, client) = asleep(Duration::from_millis(400));
    assert_eq!(Commands::wake(&*vm), Ok(()));
    assert_eq!((fake.starts.load(Ordering::SeqCst), fake.state.lock().unwrap().1, client.calls.lock().unwrap().len()), (1, true, 0));
}

#[test]
fn a_listing_sent_while_the_vm_goes_to_sleep_never_wakes_it() {
    let listing = podman_job(&crate::sandbox::rows::PS_ALL);
    let (vm, fake, client) = asleep(Duration::ZERO);
    assert!(matches!(vm.run_awake(&OperationKey("list-1".into()), &owner(), &listing), Err(VmError::Refused { reason, .. }) if reason.contains("asleep")));
    assert_eq!((fake.starts.load(Ordering::SeqCst), client.calls.lock().unwrap().len()), (0, 0));
    // As the inventory holds it: shared, behind the trait.
    let engine: Arc<dyn Engine> = Arc::new(Arc::clone(&vm));
    assert!(engine.run_awake(&OperationKey("list-2".into()), &owner(), &listing).is_err());
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    // A machine that is up answers.
    let (vm, fake, client) = with_fake_client((true, true));
    assert_eq!(vm.run_awake(&OperationKey("list-3".into()), &owner(), &listing).unwrap().exit_code, 0);
    assert_eq!((fake.starts.load(Ordering::SeqCst), client.calls.lock().unwrap().len()), (0, 1));
}

#[test]
fn a_wake_that_fails_refuses_the_job_with_its_reason() {
    let (vm, fake, client) = asleep(Duration::from_millis(200));
    *fake.start_fails.lock().unwrap() = Some("WSL would not start".into());
    match vm.run(&OperationKey("wake-2".into()), &owner(), &podman_job(&["version"])) {
        Err(VmError::Refused { reason, .. }) => assert_eq!(reason, "WSL would not start"),
        other => panic!("{other:?}"),
    }
    assert!(client.calls.lock().unwrap().is_empty(), "nothing ran");
}

#[test]
fn a_missing_cgroup_controller_is_named_not_the_internet() {
    let crun = "The sandbox image could not be built: Error: preparing container abc for attach: crun: controller `pids` is not available under /sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-abc.scope/container: OCI runtime error";
    match set_up_answer(Err(crun.into())) {
        Err(VmError::Refused { reason, fix }) => {
            assert_eq!(reason, crun);
            assert!(fix.contains("cgroup controllers") && !fix.contains("internet"), "{fix}");
        }
        other => panic!("{other:?}"),
    }
    match set_up_answer(Err("The sandbox image could not be built: Error: initializing source docker://debian: dial tcp: i/o timeout".into())) {
        Err(VmError::Refused { fix, .. }) => assert!(fix.contains("internet")),
        other => panic!("{other:?}"),
    }
    // A user session that went away under Podman: its own fix, not the internet.
    match set_up_answer(Err("The sandbox image could not be built: Error: conmon exited prematurely".into())) {
        Err(VmError::Refused { fix, .. }) => assert_eq!(fix, super::windows::SESSION_DOWN),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_service_create_wakes_the_vm_before_its_image_check() {
    let (vm, fake, client) = asleep(Duration::from_millis(200));
    *fake.start_fails.lock().unwrap() = Some("WSL would not start".into());
    let create = JobSpec { program: "service".into(), ..podman_job(&["create", "web2", "--image", "docker.io/library/nginx:1"]) };
    // The wake's own answer: the image was never asked of a sleeping VM's Podman.
    match vm.run(&OperationKey("wake-svc".into()), &owner(), &create) {
        Err(VmError::Refused { reason, .. }) => assert_eq!(reason, "WSL would not start"),
        other => panic!("{other:?}"),
    }
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "the create woke the VM");
    assert!(client.calls.lock().unwrap().is_empty(), "nothing ran");
}

#[test]
fn the_wake_is_not_counted_against_the_jobs_timeout() {
    // The job may run 150 ms; the wake before it takes 500 ms.
    let (vm, _fake, client) = asleep(Duration::from_millis(500));
    let mut quick = podman_job(&["version"]);
    quick.timeout = Duration::from_millis(150);
    assert_eq!(vm.run(&OperationKey("wake-3".into()), &owner(), &quick).map(|r| r.exit_code), Ok(0), "a job that ends in time is not timed out by the wake");
    // A job that hangs gets its whole own time after the wake, then stops.
    let (vm, _fake, client_hung) = asleep(Duration::from_millis(500));
    client_hung.hang.store(true, Ordering::SeqCst);
    let asked = Instant::now();
    assert_eq!(vm.run(&OperationKey("wake-4".into()), &owner(), &quick), Err(VmError::TimedOut { after: Duration::from_millis(150) }));
    assert!(asked.elapsed() >= Duration::from_millis(600), "wake, then the job's own time: {:?}", asked.elapsed());
    assert_eq!((client.calls.lock().unwrap().len(), client_hung.calls.lock().unwrap().len()), (1, 1));
}

#[test]
fn a_cancelled_job_stops_waiting_for_the_wake() {
    let (vm, _fake, client) = asleep(Duration::from_secs(3));
    let op = OperationKey("wake-5".into());
    let runner = {
        let (vm, op) = (Arc::clone(&vm), op.clone());
        std::thread::spawn(move || vm.run(&op, &owner(), &podman_job(&["version"])))
    };
    let asked = Instant::now();
    while vm.cancel(&op, CancelReason::ByCaller).is_err() {
        assert!(asked.elapsed() < Duration::from_secs(5), "the job never registered");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runner.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
    assert!(asked.elapsed() < Duration::from_secs(2), "{:?}", asked.elapsed());
    assert!(client.calls.lock().unwrap().is_empty());
}

fn podman_job(args: &[&str]) -> JobSpec {
    JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout: Duration::from_secs(5) }
}

#[test]
fn a_podman_job_runs_the_engines_client() {
    let (vm, fake, client) = with_fake_client((true, false));
    let ran = vm.run(&OperationKey("p1".into()), &owner(), &podman_job(&["container", "inspect", "ducky-chat-1"])).unwrap();
    assert_eq!((ran.exit_code, ran.stdout), (0, b"container inspect ducky-chat-1".to_vec()));
    assert_eq!(*client.calls.lock().unwrap(), [["container", "inspect", "ducky-chat-1"]]);
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "a stopped machine is started for a command");

    // Stale and refused machines answer their fix and run nothing.
    for state in [EngineState::Stale, EngineState::Refused { reason: "r".into(), fix: "f".into() }] {
        assert!(matches!(gate(&state), Err(VmError::Refused { .. })), "{state:?}");
    }
}

#[test]
fn a_service_job_runs_its_podman_jobs_in_order() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let service = JobSpec {
        program: "service".into(),
        args: ["rebuild", "web", "--files"].map(String::from).to_vec(),
        // Under the sandboxes folder: on Windows the VM sees nothing else of the PC.
        cwd: Some(crate::sandbox::paths::root().join("chat-1").join("work").to_string_lossy().into_owned()),
        env: Vec::new(),
        timeout: Duration::from_secs(5),
    };
    assert_eq!(vm.run(&OperationKey("s1".into()), &owner(), &service).unwrap().exit_code, 0);
    // On Windows a build starts inside the VM: `podman machine ssh <machine> '… podman build …'`.
    let build = if cfg!(windows) { "machine" } else { "build" };
    let calls = client.calls.lock().unwrap().clone();
    assert_eq!(calls.iter().map(|a| a[0].as_str()).collect::<Vec<_>>(), [build, "compose"]);
    assert!(calls[0].join(" ").contains("--isolation=oci"), "the first job is the build: {:?}", calls[0]);

    // The first failure stops the rest.
    *client.fail.lock().unwrap() = Some(build.into());
    assert_eq!(vm.run(&OperationKey("s2".into()), &owner(), &service).unwrap().exit_code, 1);
    assert_eq!(client.calls.lock().unwrap().len(), 3, "compose never ran after the failed build");
}

#[test]
fn a_compose_step_sends_its_checked_file_on_stdin() {
    let strings = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let file = std::env::temp_dir().join(format!("ducky-compose-step-{}.json", std::process::id()));
    std::fs::write(&file, b"{\"name\":\"page\"}").unwrap();
    let path = file.to_string_lossy().into_owned();
    let (args, stdin) = compose_on_stdin(&strings(&["compose", "-p", "ducky-1-page", "-f", &path, "up", "-d", "api"])).unwrap();
    assert_eq!(args, strings(&["-p", "ducky-1-page", "-f", "-", "up", "-d", "api"]), "no PC path reaches compose");
    assert_eq!(stdin.as_deref(), Some(&b"{\"name\":\"page\"}"[..]));
    let _ = std::fs::remove_file(&file);
    // A step with no file runs as is; a missing file is refused before anything runs.
    assert_eq!(compose_on_stdin(&strings(&["compose", "-p", "p", "stop", "web"])).unwrap(), (strings(&["-p", "p", "stop", "web"]), None));
    assert!(matches!(compose_on_stdin(&strings(&["compose", "-p", "p", "-f", &path, "up"])), Err(VmError::BadRequest { .. })));
}

#[test]
fn a_pulled_image_is_listed_for_its_owner_and_only_its_owner_deletes_it() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let (ours, theirs) = (OwnerKey::new("chat-1", "ours"), OwnerKey::new("chat-1", "theirs"));
    let pull = podman_job(&["pull", "-q", "docker.io/library/busybox:latest"]);
    assert!(vm.inventory().unwrap().resources.is_empty());
    // A pull that failed and a job that pulls nothing leave no claim.
    *client.fail.lock().unwrap() = Some("pull".into());
    assert_eq!(vm.run(&OperationKey("failed".into()), &ours, &pull).unwrap().exit_code, 1);
    *client.fail.lock().unwrap() = None;
    vm.run(&OperationKey("ps".into()), &ours, &podman_job(&["ps"])).unwrap();
    assert!(vm.inventory().unwrap().resources.is_empty());

    vm.run(&OperationKey("ours".into()), &ours, &pull).unwrap();
    vm.run(&OperationKey("theirs".into()), &theirs, &pull).unwrap();
    let listed = vm.inventory().unwrap().resources;
    let of = |owner: &OwnerKey| listed.iter().filter(|r| r.owner == *owner).cloned().collect::<Vec<_>>();
    let (mine, other) = (of(&ours), of(&theirs));
    assert_eq!((mine.len(), other.len(), listed.len()), (1, 1, 2), "{listed:?}");
    let (mine, other) = (mine[0].clone(), other[0].clone());

    let op = OperationKey("delete".into());
    let rmis = || client.calls.lock().unwrap().iter().filter(|a| a[0] == "rmi").cloned().collect::<Vec<_>>();
    assert_eq!(vm.delete(&op, &theirs, &mine.name, mine.generation), Err(VmError::NotOwner));
    let stale = Generation(mine.generation.0 - 1);
    assert_eq!(vm.delete(&op, &ours, &mine.name, stale), Err(VmError::RevisionConflict { expected: stale, actual: mine.generation }));
    assert_eq!(vm.inventory().unwrap().resources.len(), 2);

    vm.delete(&op, &ours, &mine.name, mine.generation).unwrap();
    assert!(rmis().is_empty(), "the other owner still holds the image");
    assert_eq!(vm.inventory().unwrap().resources, std::slice::from_ref(&other));
    assert!(matches!(vm.delete(&op, &ours, &mine.name, mine.generation), Err(VmError::NotFound { .. })));
    vm.delete(&op, &theirs, &other.name, other.generation).unwrap();
    assert_eq!(rmis(), [["rmi", "docker.io/library/busybox:latest"]], "the last claim takes the image with it, unforced");
    assert!(vm.inventory().unwrap().resources.is_empty());
}

#[test]
fn arguments_too_long_for_a_windows_command_line_are_refused_before_anything_starts() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let big = "x".repeat(64 * 1024);
    let job = podman_job(&["run", "--rm", "box", "sh", "-c", "cat", "sh", &big]);
    match vm.run(&OperationKey("big".into()), &owner(), &job) {
        Err(VmError::BadRequest { reason }) => assert!(reason.contains("32767") && reason.contains("file"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(client.calls.lock().unwrap().is_empty(), "nothing was started");
    // Quotes and backslashes count twice; a 16 KB argument fits; Linux and macOS are not limited here.
    assert!(fits_command_line(Os::Windows, &["\"".repeat(16_000)]).is_err());
    assert!(fits_command_line(Os::Windows, &["x".repeat(16 * 1024)]).is_ok());
    assert!(fits_command_line(Os::Linux, std::slice::from_ref(&big)).is_ok() && fits_command_line(Os::MacOs, &[big]).is_ok());
    // The room kept for the client's own words holds for a 240-character data root.
    let root = std::path::PathBuf::from(format!(r"C:\{}", "d".repeat(237)));
    let paths = engine::Paths { tools_root: root.join("tools"), app_data: root.clone(), lima_home: root };
    let client = engine::podman(Os::Windows, &paths, "uefn-ducky-0123456789abcdef");
    let own: usize = client.program.to_string_lossy().encode_utf16().count() + client.first_args.iter().map(|a| a.len() + 3).sum::<usize>();
    assert!(own + 3 <= CLIENT_ROOM, "the client's own words take {own} characters");
}

#[test]
fn another_program_is_a_bad_request() {
    let (vm, _fake, client) = with_fake_client((true, true));
    for program in ["sh", "cmd.exe", "/usr/bin/podman", ""] {
        let job = JobSpec { program: program.into(), ..podman_job(&["ps"]) };
        assert!(matches!(vm.run(&OperationKey(format!("x-{program}")), &owner(), &job), Err(VmError::BadRequest { .. })), "{program}");
    }
    assert!(client.calls.lock().unwrap().is_empty());
}

#[test]
fn the_box_image_is_built_through_the_real_job_rule() {
    let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let (vm, _fake, client) = with_fake_client((true, true));
    *client.fail.lock().unwrap() = Some("image".into()); // `image exists` says no
    assert_eq!(image::ensure_box_image(&*vm), Ok(image::BoxImage::Ready(image::box_image())));
    let firsts: Vec<String> = client.calls.lock().unwrap().iter().map(|a| a[0].clone()).collect();
    // The old images are looked for twice: by Ducky's label, and by the name from before it.
    assert_eq!(firsts, ["image", "run", "ps", "wait", "commit", "rm", "images", "images"]);
}

#[test]
fn the_same_operation_runs_once() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let op = OperationKey("same".into());
    let callers: Vec<_> = (0..2)
        .map(|_| {
            let (vm, op) = (Arc::clone(&vm), op.clone());
            std::thread::spawn(move || vm.run(&op, &owner(), &podman_job(&["ps"])))
        })
        .collect();
    let answers: Vec<_> = callers.into_iter().map(|c| c.join().unwrap()).collect();
    assert_eq!(answers[0], answers[1]);
    assert_eq!(vm.run(&op, &owner(), &podman_job(&["ps"])), answers[0]);
    assert_eq!(client.calls.lock().unwrap().len(), 1);
}

#[test]
fn kept_answers_stay_under_their_count_and_byte_caps() {
    let jobs = Jobs::default();
    let answer = |n: usize| Ok(JobResult { exit_code: 0, stdout: vec![b'x'; n], stderr: Vec::new() });
    // Many more small answers than the count cap: the newest stay, replayed; the oldest run again.
    for i in 0..KEPT_ANSWERS * 3 {
        jobs.once(&OperationKey(format!("k{i}")), |_| answer(10)).unwrap();
    }
    let kept = |jobs: &Jobs| {
        let s = jobs.slots.lock().unwrap();
        assert_eq!(s.by_key.len(), s.finished.len(), "every kept answer is listed once");
        (s.finished.len(), s.bytes)
    };
    assert_eq!(kept(&jobs).0, KEPT_ANSWERS);
    let last = OperationKey(format!("k{}", KEPT_ANSWERS * 3 - 1));
    assert_eq!(jobs.once(&last, |_| panic!("a recent key replays")).unwrap().stdout.len(), 10);
    let mut again = false;
    jobs.once(&OperationKey("k0".into()), |_| { again = true; answer(10) }).unwrap();
    assert!(again, "an old key runs again");
    // Big answers: the bytes cap holds well before the count cap; a lone huge one is still kept.
    for i in 0..50 {
        jobs.once(&OperationKey(format!("big{i}")), |_| answer(32 << 10)).unwrap();
        assert!(kept(&jobs).1 <= KEPT_BYTES, "after {i}: {:?}", kept(&jobs));
    }
    jobs.once(&OperationKey("huge".into()), |_| answer(KEPT_BYTES * 2)).unwrap();
    assert_eq!(kept(&jobs).0, 1, "only the newest stays");
}

#[test]
fn cancel_ends_the_run() {
    let (vm, _fake, client) = with_fake_client((true, true));
    client.hang.store(true, Ordering::SeqCst);
    let op = OperationKey("long".into());
    let running = {
        let (vm, op) = (Arc::clone(&vm), op.clone());
        std::thread::spawn(move || vm.run(&op, &owner(), &podman_job(&["build", "."])))
    };
    let began = Instant::now();
    while client.calls.lock().unwrap().is_empty() {
        assert!(began.elapsed() < Duration::from_secs(30), "no call came in 30 s");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(vm.cancel(&op, CancelReason::ByCaller), Ok(()));
    assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
    assert!(matches!(vm.cancel(&OperationKey("never".into()), CancelReason::ByCaller), Err(VmError::NotFound { .. })));
}

#[test]
fn the_caps_level_is_watched_until_decided() {
    let (vm, _fake, _client) = with_fake_client((true, false));
    assert_eq!(vm.caps_level(), CapsLevel::Watched);
    vm.remember_caps(&vm.boot_key(), CapsLevel::Each);
    assert_eq!(vm.caps_level(), CapsLevel::Each);
    // A new boot decides again; until then it is watched.
    vm.ensure().unwrap();
    assert_eq!(vm.caps_level(), CapsLevel::Watched);
}

#[test]
fn quiet_output_returns_stdout_and_never_wakes() {
    let top: Vec<String> = ["top", "ducky-c1-web", "pid", "comm"].map(String::from).to_vec();
    let (vm, _fake, _client) = with_fake_client((true, true));
    let engine: &dyn Engine = &vm;
    assert_eq!(quiet_podman(Some(engine), &top), Ok(b"top ducky-c1-web pid comm".to_vec()), "the fake echoes its args as stdout");

    let (vm, fake, client) = with_fake_client((true, false));
    let engine: &dyn Engine = &vm;
    assert!(quiet_podman(Some(engine), &top).is_err_and(|why| why.contains("asleep")));
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    assert!(client.calls.lock().unwrap().is_empty());
    assert_eq!(vm.state(), EngineState::Sleeping);
}

#[test]
fn quiet_calls_never_wake_a_sleeping_machine() {
    let (vm, fake, client) = with_fake_client((true, false));
    assert_eq!(vm.state(), EngineState::Sleeping);
    let engine: &dyn Engine = &vm;
    assert!(quiet_podman(Some(engine), &["update".into(), "--memory".into(), "512m".into(), "c1".into()]).is_err());
    assert!(cgroup_caps_with(Some(engine), "c1").is_err());
    assert!(quiet_podman(None, &["ps".into()]).is_err(), "no VM: a sentence");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
    assert!(client.calls.lock().unwrap().is_empty());
    assert_eq!(vm.state(), EngineState::Sleeping);

    // A ready machine runs them.
    let (vm, _fake, client) = with_fake_client((true, true));
    let engine: &dyn Engine = &vm;
    assert_eq!(quiet_podman(Some(engine), &["update".into(), "c1".into()]), Ok(b"update c1".to_vec()));
    assert!(cgroup_caps_with(Some(engine), "-x").is_err(), "no flag as a name");
    // The fake answers one line, not the two files: unreadable, said as a sentence.
    assert_eq!(cgroup_caps_with(Some(engine), "c1"), Err("c1's cgroup caps were unreadable.".into()));
    let calls = client.calls.lock().unwrap();
    assert_eq!(calls[0], ["update", "c1"]);
    assert_eq!(calls[1], ["exec", "c1", "cat", "/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/cpu.max"]);
    // An image without `cat`: Podman is asked instead.
    assert_eq!(calls[2], ["inspect", "--type", "container", "--format", SET_CAPS, "c1"]);
}

#[test]
fn a_container_without_cat_shows_the_caps_podman_set() {
    assert_eq!(set_caps("268435456 1000000000\n"), Some(("268435456".into(), "100000 100000".into())));
    let (memory, cpu) = set_caps("6442450944 500000000").unwrap();
    assert_eq!(limits::parse_cgroup(&memory, &cpu), (Some(6144), Some(0.5)));
    assert_eq!(set_caps("0 0"), Some(("max".into(), "max".into())), "no cap");
    assert_eq!(set_caps("Error: no such container"), None);
}

fn service_job(args: &[&str]) -> JobSpec {
    JobSpec { program: "service".into(), ..podman_job(args) }
}

#[test]
fn a_cluster_start_job_never_reaches_podman() {
    let (vm, fake, client) = with_fake_client((true, false));
    let ran = vm.run(&OperationKey("c1".into()), &owner(), &service_job(&["cluster-start", "dev"])).unwrap();
    assert_eq!(ran.exit_code, 0);
    assert_eq!(serde_json::from_slice::<Value>(&ran.stdout).unwrap()["state"], "running");
    assert_eq!(client.clusters.load(Ordering::SeqCst), 1);
    assert!(client.calls.lock().unwrap().is_empty(), "no podman step");
    assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "the engine's start rule still applies");

    // A refusal is the job's failure with its own sentence.
    *client.fail.lock().unwrap() = Some("cluster-start".into());
    let refused = vm.run(&OperationKey("c2".into()), &owner(), &service_job(&["cluster-start", "dev"])).unwrap();
    assert_eq!((refused.exit_code, refused.stderr), (1, b"2 clusters are already running.".to_vec()));
    assert!(client.calls.lock().unwrap().is_empty());
}

#[test]
fn a_transfer_job_runs_the_archive_path() {
    let (vm, _fake, client) = with_fake_client((true, true));
    let job = service_job(&["transfer", "web", "import", "C:/Users/me/web.tar"]);
    let ran = vm.run(&OperationKey("t1".into()), &owner(), &job).unwrap();
    assert_eq!(ran.exit_code, 0);
    assert_eq!(*client.transfers.lock().unwrap(), [["import", "C:/Users/me/web.tar"]]);
    assert!(client.calls.lock().unwrap().is_empty(), "no podman step");

    *client.fail.lock().unwrap() = Some("transfer".into());
    let refused = vm.run(&OperationKey("t2".into()), &owner(), &job).unwrap();
    assert_eq!((refused.exit_code, refused.stderr), (1, b"That archive is bigger than the disk has room for.".to_vec()));

    // One run per operation.
    assert_eq!(vm.run(&OperationKey("t1".into()), &owner(), &job).unwrap(), ran);
    assert_eq!(client.transfers.lock().unwrap().len(), 2);
}

#[test]
fn cancel_reaches_a_running_transfer() {
    let (vm, _fake, client) = with_fake_client((true, true));
    client.hang.store(true, Ordering::SeqCst);
    let op = OperationKey("long-transfer".into());
    let running = {
        let (vm, op) = (Arc::clone(&vm), op.clone());
        std::thread::spawn(move || vm.run(&op, &owner(), &service_job(&["transfer", "web", "export", "web", "C:/out.tar"])))
    };
    let began = Instant::now();
    while client.transfers.lock().unwrap().is_empty() {
        assert!(began.elapsed() < Duration::from_secs(30), "no transfer began in 30 s");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(vm.cancel(&op, CancelReason::ByCaller), Ok(()));
    assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
}

#[test]
fn a_cancelled_rebuild_finishes_its_stop_then_runs_its_undo() {
    let (vm, _fake, client) = with_fake_client((true, true));
    *client.slow.lock().unwrap() = Some(("stop".into(), Duration::from_millis(200)));
    let steps: Vec<JobSpec> = [&["create", "api-next"][..], &["stop", "--time", "10", "api"], &["rm", "-f", "api"], &["rename", "api-next", "api"], &["start", "api"]].iter().map(|a| podman_job(a)).collect();
    let undo: Vec<JobSpec> = [&["rename", "api-next", "api"][..], &["rm", "-f", "--ignore", "api-next"], &["start", "api"]].iter().map(|a| podman_job(a)).collect();
    let cancel = Arc::new(Cancel::default());
    let running = {
        let (vm, cancel, steps, undo) = (Arc::clone(&vm), Arc::clone(&cancel), steps.clone(), undo.clone());
        std::thread::spawn(move || vm.run_steps(&owner(), &steps, &undo, &cancel))
    };
    let began = Instant::now();
    while !client.calls.lock().unwrap().iter().any(|c| c[0] == "stop") {
        assert!(began.elapsed() < Duration::from_secs(30), "no stop came in 30 s");
        std::thread::sleep(Duration::from_millis(5));
    }
    cancel.set(CancelReason::ByCaller);
    assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
    assert_eq!(client.cut.load(Ordering::SeqCst), 0, "the stop was killed halfway");
    let calls: Vec<Vec<String>> = client.calls.lock().unwrap().clone();
    let ran: Vec<Vec<String>> = steps[..2].iter().chain(&undo).map(|j| j.args.clone()).collect();
    assert_eq!(calls, ran, "no rebuild step after the cancel, then the whole undo");

    // A job without an undo is still cancelled inside its step.
    let one = [podman_job(&["stop", "web"])];
    let cancel = Arc::new(Cancel::default());
    let running = {
        let (vm, cancel, one) = (Arc::clone(&vm), Arc::clone(&cancel), one.clone());
        std::thread::spawn(move || vm.run_steps(&owner(), &one, &[], &cancel))
    };
    let began = Instant::now();
    while client.calls.lock().unwrap().len() < ran.len() + 1 {
        assert!(began.elapsed() < Duration::from_secs(30), "the next step did not begin in 30 s");
        std::thread::sleep(Duration::from_millis(5));
    }
    cancel.set(CancelReason::ByCaller);
    assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
    assert_eq!(client.cut.load(Ordering::SeqCst), 1);
}

#[test]
fn a_name_says_whose_it_is() {
    for name in ["ducky-chat-a", "ducky-vol-chat-a.shop.db", "localhost/ducky-chat-a/api:dev", "ducky-chat-a/api:dev"] {
        assert!(says(name, "chat-a"), "{name}");
        assert!(!says(name, "chat-b"), "{name}");
    }
    assert!(!says("docker.io/library/alpine:3.20", "chat-a") && !says("", "chat-a"));
}

#[test]
fn every_vm_module_file_is_declared() {
    let declared = SOURCE;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sandbox/vm");
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "rs") {
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            if !declared.contains(&format!("pub mod {stem};")) && !WAITING.contains(&stem.as_str()) {
                missing.push(stem);
            }
        }
    }
    assert!(missing.is_empty(), "files under sandbox/vm/ never compiled (add `pub mod <name>;` to vm.rs): {missing:?}");
    for stem in WAITING {
        assert!(dir.join(format!("{stem}.rs")).exists(), "{stem}.rs is gone: drop it from WAITING");
        assert!(!declared.contains(&format!("pub mod {stem};")), "{stem} is declared now: drop it from WAITING");
    }
}

#[test]
fn stale_generation_delete_is_a_revision_conflict_and_starts_nothing() {
    let fake = FakeEngine::new(
        EngineState::Sleeping,
        vec![ResourceRef { owner: owner(), name: "img".into(), generation: Generation(3) }],
    );
    let err = fake.delete(&OperationKey("d1".into()), &owner(), "img", Generation(2)).unwrap_err();
    assert_eq!(err, VmError::RevisionConflict { expected: Generation(2), actual: Generation(3) });
    assert_eq!(fake.starts(), 0);
    assert_eq!(fake.state(), EngineState::Sleeping);
    assert_eq!(fake.inventory().unwrap().resources.len(), 1);
}

#[test]
fn two_callers_with_one_request_run_it_once() {
    let fake = Arc::new(FakeEngine::ready());
    let op = OperationKey("same".into());
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (fake, op) = (fake.clone(), op.clone());
            std::thread::spawn(move || fake.run(&op, &owner(), &job()))
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0].as_ref().unwrap().stdout, b"a b c");
    assert_eq!(fake.executions(), 1);
}

#[test]
fn reads_leave_a_sleeping_engine_asleep() {
    let fake = FakeEngine::sleeping();
    assert_eq!(fake.inventory().unwrap().state, EngineState::Sleeping);
    assert_eq!(fake.state(), EngineState::Sleeping);
    assert_eq!(fake.starts(), 0);
}

#[test]
fn stale_and_refused_engines_refuse_with_a_fix() {
    for fake in [FakeEngine::stale(), FakeEngine::refused()] {
        match fake.run(&OperationKey("x".into()), &owner(), &job()) {
            Err(VmError::Refused { fix, .. }) => assert!(!fix.is_empty()),
            other => panic!("expected refusal, got {other:?}"),
        }
        assert_eq!(fake.executions(), 0);
    }
}

#[test]
fn unimplemented_operations_stay_unavailable() {
    let fake = FakeEngine::ready();
    assert_eq!(fake.budget(), Err(VmError::Unavailable { op: "budget" }));
    assert_eq!(fake.install_status(), Err(VmError::Unavailable { op: "install_status" }));
    assert_eq!(
        fake.cancel(&OperationKey("x".into()), CancelReason::ByCaller),
        Err(VmError::Unavailable { op: "cancel" })
    );
}

#[test]
fn job_spec_refuses_bad_input() {
    let mut j = job();
    j.timeout = Duration::ZERO;
    assert!(j.validate().is_err());
    let mut j = job();
    j.args.push("a\0b".into());
    assert!(j.validate().is_err());
    let mut j = job();
    j.env.push(("A=B".into(), "x".into()));
    assert!(j.validate().is_err());
    assert!(job().validate().is_ok());
}

// ---- rows left running after a crash

/// This run of Ducky began at 1000: rows started before it are an earlier run's.
const BORN: u64 = 1000;

const CRASH_PS: &str = r#"[
      {"Id":"o1","Names":["web"],"Image":"nginx","State":"running","StartedAt":100,"Labels":{"ducky.chat":"c1"},"Ports":[{"host_port":8080,"range":1}]},
      {"Id":"n1","Names":["api"],"Image":"python:3.12","State":"running","StartedAt":2000,"Labels":{"ducky.chat":"c1"}},
      {"Id":"f1","Names":["ducky-c1-lookalike"],"Image":"nginx","State":"running","StartedAt":100,"Labels":{"ducky.chatty":"c1"}},
      {"Id":"s1","Names":["shop-web"],"Image":"nginx","State":"running","StartedAt":100,
       "Labels":{"ducky.chat":"c2","com.docker.compose.project":"shop","com.docker.compose.service":"web"}},
      {"Id":"s2","Names":["shop-db"],"Image":"postgres","State":"running","StartedAt":100,
       "Labels":{"ducky.chat":"c2","com.docker.compose.project":"shop","com.docker.compose.service":"db"}},
      {"Id":"p0","Names":["blog-pod-infra"],"Image":"pause","State":"running","StartedAt":100,"PodName":"blog-pod","IsInfra":true,"Labels":{"ducky.chat":"gone"}},
      {"Id":"p1","Names":["blog-pod-wp"],"Image":"wordpress","State":"running","StartedAt":100,"PodName":"blog-pod","Labels":{"ducky.chat":"gone"}},
      {"Id":"b1","Names":["ducky-box-c1"],"Image":"ducky-box","State":"running","StartedAt":100,"Labels":{"ducky.chat":"c1","ducky.box":"1"}},
      {"Id":"x1","Names":["old-job"],"Image":"alpine","State":"exited","StartedAt":100,"Labels":{"ducky.chat":"c1"}}
    ]"#;

/// An engine found after a crash: `ps` answers [`CRASH_PS`], every call is recorded.
struct Crashed {
    state: EngineState,
    calls: Mutex<Vec<Vec<String>>>,
    /// An argument whose call exits 1.
    fail: Option<&'static str>,
}

impl Crashed {
    fn new(state: EngineState) -> Crashed {
        Crashed { state, calls: Mutex::new(Vec::new()), fail: None }
    }
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl Commands for Crashed {
    fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        self.calls.lock().unwrap().push(job.args.clone());
        let failed = self.fail.is_some_and(|f| job.args.iter().any(|a| a == f));
        let stdout = if job.args[0] == "ps" { CRASH_PS.as_bytes().to_vec() } else { Vec::new() };
        Ok(JobResult { exit_code: i32::from(failed), stdout, stderr: b"no such container".to_vec() })
    }
}
impl Health for Crashed {
    fn state(&self) -> EngineState {
        self.state.clone()
    }
}
impl Storage for Crashed {}
impl Capacity for Crashed {}
impl Services for Crashed {}
impl Recovery for Crashed {}
impl Installer for Crashed {}

fn chat_exists(chat: &str) -> bool {
    chat != "gone"
}

fn listed(engine: &Crashed, book: &RecoveryBook) -> RecoveryState {
    orphans_with(Some(engine), book, BORN, 5000)
}

fn names(state: &RecoveryState) -> Vec<&str> {
    state.orphans.iter().map(|o| o.name.as_str()).collect()
}

#[test]
fn only_an_earlier_runs_labelled_rows_are_orphans() {
    let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
    let state = listed(&engine, &book);
    // `api` started in this run, the lookalike has no `ducky.chat` label, the box and
    // the exited job are not rows left running.
    assert_eq!(names(&state), ["web", "shop", "blog-pod"]);
    assert_eq!(engine.calls(), [["ps", "--pod", "--format", "json"]]);

    let out = state.to_json();
    assert_eq!(out["needed"], true);
    assert_eq!(out["actions"], json!(["adopt", "stop_all", "forget"]));
    assert_eq!(out["generation"], state.generation);
    let web = &out["orphans"][0];
    assert_eq!(
        (web["id"].as_str(), web["kind"].as_str(), web["name"].as_str(), web["state"].as_str(), web["budget"].as_str()),
        (Some("container:c1:web"), Some("container"), Some("web"), Some("running"), Some("containers"))
    );
    assert_eq!((web["conv_id"].as_str(), web["image"].as_str(), &web["ports"], web["updated"].as_u64()), (Some("c1"), Some("nginx"), &json!([8080]), Some(5000)));
    assert_eq!((out["orphans"][1]["kind"].as_str(), out["orphans"][1]["project"].as_str()), (Some("stack"), Some("shop")));
    assert_eq!(out["orphans"][2]["kind"], "stack", "a pod shows as a group: the tab has no pod kind");
    assert!(!out.to_string().contains("lookalike"), "a foreign container is never listed");

    // The same rows again: the same generation.
    assert_eq!(listed(&engine, &book).generation, state.generation);
}

#[test]
fn adopt_gives_rows_back_to_chats_that_still_exist() {
    let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
    let seen = listed(&engine, &book).generation;
    let done = recover_with(Some(&engine), &book, &chat_exists, "adopt", seen, 5001).unwrap();
    assert_eq!(done.done, ["web", "shop"]);
    assert_eq!(done.left.len(), 1, "blog-pod's chat is gone: {:?}", done.left);
    assert_ne!(done.generation, seen);
    assert_eq!(engine.calls().len(), 1, "adopting runs nothing in the engine");

    let job = done.to_json();
    assert_eq!((job["action"].as_str(), job["state"].as_str(), job["verb"].as_str()), (Some("recover"), Some("done"), Some("adopt")));
    assert!(job["error"].as_str().is_some_and(|e| e.contains("blog-pod")));

    // `web` and `shop` are under their chats again; only the ownerless pod is left.
    assert_eq!(names(&listed(&engine, &book)), ["blog-pod"]);
}

#[test]
fn stop_all_stops_the_orphans_and_keeps_their_data() {
    let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
    let seen = listed(&engine, &book).generation;
    let done = recover_with(Some(&engine), &book, &chat_exists, "stop_all", seen, 5001).unwrap();
    assert_eq!(done.done, ["web", "shop", "blog-pod"]);
    let calls = engine.calls();
    assert_eq!(calls[1..], [vec!["stop", "web"], vec!["stop", "shop-web", "shop-db"], vec!["pod", "stop", "blog-pod"]]);
    let words: Vec<&String> = calls.iter().flatten().collect();
    for never in ["rm", "volume", "prune", "kill", "api", "ducky-c1-lookalike", "ducky-box-c1"] {
        assert!(!words.iter().any(|w| *w == never), "{never} in {calls:?}");
    }

    // A stop that fails leaves its row listed and says why.
    let (mut engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
    engine.fail = Some("web");
    let seen = listed(&engine, &book).generation;
    let done = recover_with(Some(&engine), &book, &chat_exists, "stop_all", seen, 5001).unwrap();
    assert_eq!(done.done, ["shop", "blog-pod"]);
    assert!(done.left[0].0 == "web" && done.left[0].1.contains("no such container"), "{:?}", done.left);
}

#[test]
fn forget_drops_the_records_and_touches_nothing() {
    let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
    let seen = listed(&engine, &book).generation;
    let done = recover_with(Some(&engine), &book, &chat_exists, "forget", seen, 5001).unwrap();
    assert_eq!(done.done.len(), 3);
    assert_eq!(engine.calls().len(), 1, "only the listing ran");
    let after = listed(&engine, &book);
    assert!(after.orphans.is_empty());
    assert_eq!(after.to_json()["needed"], false);
    assert_eq!(after.to_json()["actions"], json!([]));
}

#[test]
fn a_stale_generation_and_an_unknown_action_change_nothing() {
    let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
    let seen = listed(&engine, &book).generation;
    assert!(recover_with(Some(&engine), &book, &chat_exists, "stop_all", seen + 1, 5001).is_err_and(|e| e.contains("changed")));
    for action in ["delete", "remove", "", "ADOPT", "stop"] {
        assert!(recover_with(Some(&engine), &book, &chat_exists, action, seen, 5001).is_err(), "{action}");
    }
    assert_eq!(engine.calls().len(), 1, "nothing ran");
    let again = listed(&engine, &book);
    assert_eq!((names(&again), again.generation), (vec!["web", "shop", "blog-pod"], seen));
}

#[test]
fn an_engine_that_is_off_is_never_called() {
    for state in [EngineState::Sleeping, EngineState::Absent, EngineState::Starting, EngineState::Stopping] {
        let (engine, book) = (Crashed::new(state.clone()), RecoveryBook::default());
        let found = listed(&engine, &book);
        assert!(found.orphans.is_empty() && !found.note.is_empty(), "{state:?}");
        let out = found.to_json();
        assert_eq!((out["needed"].as_bool(), out["engine"].as_str()), (Some(false), Some("stopped")), "{state:?}");
        assert!(recover_with(Some(&engine), &book, &chat_exists, "stop_all", found.generation, 5001).is_err(), "{state:?}");
        assert!(engine.calls().is_empty(), "{state:?}");
    }
    // A PC that never set the VM up.
    let found = orphans_with(None, &RecoveryBook::default(), BORN, 5000);
    assert!(found.orphans.is_empty() && !found.note.is_empty());
}
