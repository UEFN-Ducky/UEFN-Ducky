//! How this machine is walled (S2.2): one answer for every sandbox call.
//!
//! [`level_from`] is the pure choice: native walls when MXC's request-aware probe accepts our
//! real rules *and* a walled no-op really starts; Ducky's Linux VM when native is missing and
//! the VM is ready (or `DUCKY_SANDBOX_WALLS=vm` asks for it); else [`Level::Missing`] with the
//! fix, word for word. [`level`] keeps a working answer for the run and measures a `Missing`
//! one again (at most every [`RECHECK`]), so a VM set up meanwhile counts without a restart; it
//! blocks (probe + up to 10 s of self-test), so callers run it in `spawn_blocking`
//! ([`level_async`]), never at start-up.

use super::{adapter_for, Adapter, CommandSpec, Inherit, Loopback, Os, Policy, VmReq, POLICY_VERSION};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The environment variable that forces a level: `vm`, or `off` (debug builds only).
pub const ENV: &str = "DUCKY_SANDBOX_WALLS";
/// The walled no-op must finish within this.
pub const SELF_TEST_LIMIT: Duration = Duration::from_secs(10);

pub const WINDOWS_FIX: &str =
    "Install the latest Windows 11 update (the walls need build 26100.9278 or newer), or turn on WSL.";
pub const MACOS_FIX: &str = "The walls need macOS 15 or newer.";
pub const OFF_REFUSED: &str =
    "The sandbox walls cannot be switched off in this build; remove DUCKY_SANDBOX_WALLS=off.";
pub const OFF_WHY: &str = "The sandbox walls are switched off (DUCKY_SANDBOX_WALLS=off, debug builds only).";
/// The Linux VM was set up here, but gives no clear answer yet: mostly in the seconds after
/// Ducky was closed and opened again, while the earlier Ducky's stop is still under way.
pub const VM_BUSY: &str = "Ducky's Linux VM is not answering yet: it may still be switching off or starting. Try again in a few seconds.";
/// How long a measure waits for such a VM before it answers [`VM_BUSY`].
const VM_WAIT: Duration = Duration::from_secs(10);
const VM_LOOK_AGAIN: Duration = Duration::from_millis(500);
pub const NO_WALLS_OS: &str = "Ducky has no sandbox walls for this operating system.";

/// How a sandbox run is fenced on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Level {
    /// OS walls, with the backend that holds them: `processcontainer`, `seatbelt` or `bubblewrap`.
    Native(&'static str),
    /// Ducky's Linux VM stands in for missing native walls.
    Vm,
    /// No walls: every sandbox run is refused with this fix.
    Missing(String),
    /// `DUCKY_SANDBOX_WALLS=off` in a debug build: nothing is wrapped. Never in production.
    Off,
}

impl Level {
    /// The fix to show when there are no walls.
    pub fn why(&self) -> Option<&str> {
        match self {
            Level::Missing(why) => Some(why),
            Level::Off => Some(OFF_WHY),
            _ => None,
        }
    }

    /// The same answer in the interface's shape (`walls::select`'s [`super::Level`]).
    pub fn to_select(&self) -> super::Level {
        match self {
            Level::Native(_) => super::Level::Native,
            Level::Vm => super::Level::Vm,
            Level::Missing(why) => super::Level::Missing(why.clone()),
            Level::Off => super::Level::Off,
        }
    }
}

/// The native walls' backend on `os`.
pub fn backend(os: Os) -> &'static str {
    match os {
        Os::Windows => "processcontainer",
        Os::Mac => "seatbelt",
        Os::Linux => "bubblewrap",
    }
}

/// The first Windows build (and revision) whose walls [`WINDOWS_FIX`] asks for.
const MIN_WINDOWS: (u32, u32) = (26100, 9278);

/// A failed probe's fix for `os` on this PC's Windows build ([`probe_fix_on`]).
pub fn probe_fix(os: Os, probe_error: &str) -> String {
    probe_fix_on(os, probe_error, if os == Os::Windows { windows_build() } else { None })
}

/// A failed probe's fix for `os`. Linux keeps the adapter's text (its probe names the distro's
/// install command), but a refused user namespace is the AppArmor fix. Windows asks for the
/// update only when `build` is older than [`MIN_WINDOWS`] or unread; on a build that is new
/// enough an update can't help, so the probe's own reason is told.
pub fn probe_fix_on(os: Os, probe_error: &str, build: Option<(u32, u32)>) -> String {
    match os {
        Os::Windows if build.is_some_and(|build| build >= MIN_WINDOWS) => format!(
            "This Windows can't start the walls: {}. Turn on WSL to use Ducky's Linux VM instead.",
            probe_error.trim().trim_end_matches('.')
        ),
        Os::Windows => WINDOWS_FIX.to_string(),
        Os::Mac => MACOS_FIX.to_string(),
        Os::Linux => linux_fix(probe_error, &os_release()).unwrap_or_else(|| probe_error.trim().to_string()),
    }
}

/// Linux: the fix Ducky knows for MXC's error (the AppArmor rule, a package to install), or
/// `None` for an error it does not know.
fn linux_fix(error: &str, os_release: &str) -> Option<String> {
    let known = super::linux::linux_reason(error, os_release);
    (known != error).then_some(known)
}

/// `/etc/os-release` (empty off Linux): which install command a missing package gets.
#[allow(clippy::disallowed_methods)] // sync: measuring the level blocks, callers use spawn_blocking (`level_async`)
fn os_release() -> String {
    std::fs::read_to_string("/etc/os-release").unwrap_or_default()
}

/// This PC's Windows build and revision (`26100.9278` is `(26100, 9278)`), from the registry:
/// `GetVersionEx` hides the real build.
#[cfg(windows)]
fn windows_build() -> Option<(u32, u32)> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let (name, mut text, mut bytes) = (wide("CurrentBuildNumber"), [0u16; 32], 64u32);
    // SAFETY: `key` and `name` end in NUL; `text` holds `bytes` bytes.
    let read = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes) } == 0;
    let build = read.then(|| String::from_utf16_lossy(&text[..(bytes as usize / 2).min(text.len())]).trim_end_matches('\0').parse::<u32>().ok()).flatten()?;
    let (name, mut revision, mut bytes) = (wide("UBR"), 0u32, 4u32);
    // SAFETY: `key` and `name` end in NUL; `revision` holds the 4 bytes a DWORD takes.
    let read = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), std::ptr::from_mut(&mut revision).cast(), &mut bytes) } == 0;
    read.then_some((build, revision))
}

#[cfg(not(windows))]
fn windows_build() -> Option<(u32, u32)> {
    None
}

/// The self-test's failure, word for word.
pub fn self_test_fix(error: &str) -> String {
    format!("The walls did not start: {}.", error.trim().trim_end_matches('.'))
}

/// The plain sentence before Windows' own reason (an HRESULT). It promises no fix: none is proven.
pub const WINDOWS_NO_START: &str = "Windows could not start the sandbox walls on this PC.";

/// A failed walled no-op's reason on `os`: Windows' raw code gets a plain sentence first, and
/// on Linux a refused user namespace (the `uid_map` write, whatever MXC wrote around it) gets
/// Ducky's own words, which the panel's AppArmor button answers, and a missing package its
/// install command. The raw error goes to the log ([`measure`]), not to the person.
pub fn start_fix(os: Os, error: &str) -> String {
    match os {
        Os::Windows => format!("{WINDOWS_NO_START} {}", self_test_fix(error)),
        Os::Linux => linux_fix(error, &os_release()).unwrap_or_else(|| self_test_fix(error)),
        Os::Mac => self_test_fix(error),
    }
}

/// Production builds refuse `off`; debug builds (and tests) allow it.
pub const PRODUCTION: bool = !cfg!(debug_assertions);

/// The pure choice, in a production or debug build per [`PRODUCTION`].
pub fn level_from(
    os: Os,
    probe: &Result<(), String>,
    self_test: &Result<(), String>,
    vm: &VmReq,
    env: Option<&str>,
) -> Level {
    level_in(PRODUCTION, os, probe, self_test, vm, env)
}

/// [`level_from`] with the build kind given, so tests cover both.
pub fn level_in(
    production: bool,
    os: Os,
    probe: &Result<(), String>,
    self_test: &Result<(), String>,
    vm: &VmReq,
    env: Option<&str>,
) -> Level {
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("off") if production => return Level::Missing(OFF_REFUSED.to_string()),
        Some("off") => return Level::Off,
        Some("vm") if vm.holds() => return Level::Vm,
        Some("vm") => {
            return Level::Missing(format!(
                "DUCKY_SANDBOX_WALLS=vm, but Ducky's Linux VM is not ready. To fix: {}.",
                vm.missing().join("; ")
            ))
        }
        _ => {}
    }
    let native = match (probe, self_test) {
        (Ok(()), Ok(())) => return Level::Native(backend(os)),
        (Err(e), _) => probe_fix(os, e),
        (Ok(()), Err(e)) => start_fix(os, e),
    };
    if vm.holds() {
        Level::Vm
    } else {
        Level::Missing(native)
    }
}

/// The `walls`, `walls_backend` and (when `walls` is `false`) `walls_why` fields that
/// `open_sandbox` and `status` add to their answers.
pub fn walls_fields(level: &Level) -> Map<String, Value> {
    let mut out = Map::new();
    let (walls, backend) = match level {
        Level::Native(b) => (Value::from("native"), Value::from(*b)),
        Level::Vm => (Value::from("vm"), Value::from("vm")),
        Level::Missing(_) | Level::Off => (Value::Bool(false), Value::Null),
    };
    out.insert("walls".into(), walls);
    out.insert("walls_backend".into(), backend);
    if let Some(why) = level.why() {
        out.insert("walls_why".into(), Value::from(why));
    }
    out
}

/// Adds [`walls_fields`] to an answer object (anything else is left as is).
pub fn add_walls(answer: &mut Value, level: &Level) {
    if let Some(obj) = answer.as_object_mut() {
        obj.extend(walls_fields(level));
    }
}

// ---- measuring this machine ---------------------------------------------------------------

/// A working level, kept for the run: it never changes mid-run (no silent downgrade or upgrade).
static LEVEL: OnceLock<Level> = OnceLock::new();
/// The last `Missing` answer: when it was measured, when the VM was last looked at, and how
/// many measures in a row found no walls.
struct Missed {
    at: Instant,
    looked: Instant,
    level: &'static Level,
    misses: u32,
}
type Last = Mutex<Option<Missed>>;
static MISSING: Last = Mutex::new(None);
static VM_CHECK: OnceLock<fn() -> VmReq> = OnceLock::new();
/// A `Missing` answer is measured again after this, then after twice as long each time, up to
/// [`RECHECK_MAX`]: on Windows every failed measure leaves an AppContainer profile and two
/// firewall rules behind (Windows makes them inside the failing call and names them itself,
/// so Ducky can't remove them), and a PC whose walls are down must not gain one every 5 s.
pub const RECHECK: Duration = Duration::from_secs(5);
pub const RECHECK_MAX: Duration = Duration::from_secs(600);

/// The wait after `misses` measures in a row found no walls: `first`, doubling, at most [`RECHECK_MAX`].
fn backoff(first: Duration, misses: u32) -> Duration {
    first.saturating_mul(1u32 << misses.saturating_sub(1).min(16)).min(RECHECK_MAX)
}

/// S6.4 plugs in its VM readiness check here; until then the VM never counts as ready.
pub fn connect_vm(check: fn() -> VmReq) {
    let _ = VM_CHECK.set(check);
}

/// The working level once one was measured; never measures (a read for answers that must not block).
pub fn measured() -> Option<&'static Level> {
    LEVEL.get()
}

/// This machine's level. Blocks: call from `spawn_blocking` ([`level_async`]).
pub fn level() -> &'static Level {
    level_with(&LEVEL, &MISSING, &measure, &vm_ready, RECHECK, Instant::now())
}

/// [`level`] measured now, whatever the back-off says: the person asked (the tab's check, a
/// fix they just applied). Blocks like [`level`].
pub fn recheck() -> &'static Level {
    level_with(&LEVEL, &MISSING, &measure, &vm_ready, Duration::ZERO, Instant::now())
}

fn vm_ready() -> bool {
    VM_CHECK.get().is_some_and(|check| check().holds())
}

/// The VM's readiness from one read of its state, and whether that read is only "no clear
/// answer" from a VM that was set up here. [`VmReq`] alone can't say that: there it reads as a
/// VM that isn't installed. Never wakes the machine. The level is the PC's, so the shared machine
/// answers for it.
fn look_at_vm() -> (VmReq, bool) {
    use crate::sandbox::vm::{self, engine::Driver};
    // Not connected: the VM never counts ([`connect_vm`]).
    let Some(engine) = VM_CHECK.get().and_then(|_| vm::production()) else { return (VmReq::default(), false) };
    let state = engine.state();
    let busy = no_clear_answer(&state) && vm::engine::PodmanDriver::for_this_ducky().set_up_before();
    (vm::req_from(Some(state)), busy)
}

fn no_clear_answer(state: &crate::sandbox::vm::EngineState) -> bool {
    use crate::sandbox::vm::{engine::NOT_ANSWERING, EngineState};
    matches!(state, EngineState::Refused { reason, .. } if reason.starts_with(NOT_ANSWERING))
}

/// `got`, unless it found no walls while the VM is only busy ([`look_at_vm`]): then the VM is
/// looked at until it answers (`again` decides from that answer) or `limit` is over
/// ([`VM_BUSY`]). It never lets a run through by itself: only `again` can answer walls.
#[allow(clippy::disallowed_methods)] // sync: measuring the level blocks, callers use spawn_blocking (`level_async`)
fn once_vm_answers(got: Level, look: &dyn Fn() -> (VmReq, bool), again: &dyn Fn(&VmReq) -> Level, limit: Duration, pause: Duration) -> Level {
    if !matches!(&got, Level::Missing(why) if why != OFF_REFUSED) {
        return got;
    }
    let start = Instant::now();
    loop {
        let (vm, busy) = look();
        if !busy {
            return again(&vm);
        }
        if start.elapsed() >= limit {
            return Level::Missing(VM_BUSY.to_string());
        }
        std::thread::sleep(pause);
    }
}

/// A working answer once and for good; `Missing` measured again after [`backoff`] from
/// `recheck`. Inside the back-off the VM is still looked at every `recheck` (`vm_ready`, no
/// walled start), so a VM set up meanwhile counts at once. The lock is held while measuring,
/// so two callers never measure at once.
fn level_with(
    working: &'static OnceLock<Level>,
    missing: &Last,
    measure: &dyn Fn() -> Level,
    vm_ready: &dyn Fn() -> bool,
    recheck: Duration,
    now: Instant,
) -> &'static Level {
    if let Some(level) = working.get() {
        return level;
    }
    let mut last = missing.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(missed) = last.as_mut() {
        if now.saturating_duration_since(missed.at) < backoff(recheck, missed.misses) {
            let due = now.saturating_duration_since(missed.looked) >= recheck;
            if due {
                missed.looked = now;
            }
            if !(due && vm_ready()) {
                return missed.level;
            }
        }
    }
    let got = measure();
    if !matches!(got, Level::Missing(_)) {
        return working.get_or_init(|| got);
    }
    // ponytail: leaked only when the fix's text changes, so a few small strings per run at most.
    let level: &'static Level = match last.as_ref() {
        Some(missed) if *missed.level == got => missed.level,
        _ => Box::leak(Box::new(got)),
    };
    let misses = last.as_ref().map_or(1, |missed| missed.misses.saturating_add(1));
    *last = Some(Missed { at: now, looked: now, level, misses });
    level
}

// ---- each sandbox's OS choice --------------------------------------------------------------

/// The saved OS id for `chat` (`"ubuntu"`, ...), `""` when none or the file is unreadable.
pub fn chosen_os(chat: &str) -> String {
    chosen_in(&crate::sandbox::paths::os_choices_path(), chat)
}

/// Saves `id` for `chat`; `""` removes the entry (back to this PC). In a version that leaves
/// the Linux box out (`vm::not_in_this_version`) nothing is saved and its sentence is answered.
pub fn choose_os(chat: &str, id: &str) -> Result<(), String> {
    use crate::sandbox::vm::{not_in_this_version, Later};
    if let (false, Some(why)) = (id.is_empty(), not_in_this_version(Later::BoxOs)) {
        return Err(why.to_string());
    }
    choose_in(&crate::sandbox::paths::os_choices_path(), chat, id)
}

/// A choice as an earlier build saved it, for tests of what such a sandbox answers now.
#[cfg(test)]
pub(crate) fn choose_saved(chat: &str, id: &str) -> Result<(), String> {
    choose_in(&crate::sandbox::paths::os_choices_path(), chat, id)
}

/// The level for one sandbox: the PC's [`level`] unless the sandbox chose a Linux box.
/// Blocks like [`level`].
pub fn level_for(chat: &str) -> Level {
    let chosen = if chat.is_empty() { String::new() } else { chosen_os(chat) };
    if chosen.is_empty() {
        return level().clone();
    }
    let (pc, vm) = (level(), VM_CHECK.get().map(|check| check()).unwrap_or_default());
    let got = level_for_choice(pc, &chosen, &vm);
    if got.why() == Some(crate::sandbox::vm::SAVED_BOX_OS) {
        return got;
    }
    // Asked per sandbox and never kept: one more look, no wait.
    once_vm_answers(got, &look_at_vm, &|vm| level_for_choice(pc, &chosen, vm), Duration::ZERO, VM_LOOK_AGAIN)
}

/// The pure answer: a chosen Linux box runs in the VM or is refused, never on the native walls.
fn level_for_choice(pc: &Level, chosen: &str, vm: &VmReq) -> Level {
    use crate::sandbox::vm::{not_in_this_version, Later, SAVED_BOX_OS};
    // In a version that leaves the box out, a choice an earlier build saved is refused with the
    // way back. Never the box, and never this PC's walls without the person switching back.
    if !chosen.is_empty() && *pc != Level::Off && not_in_this_version(Later::BoxOs).is_some() {
        return Level::Missing(SAVED_BOX_OS.to_string());
    }
    match pc {
        _ if chosen.is_empty() => pc.clone(),
        Level::Off => Level::Off,
        _ if vm.holds() => Level::Vm,
        _ => Level::Missing(format!(
            "This sandbox is set to run Linux in Ducky's Linux VM, which this PC can't start: {}. Set the VM up in the Sandbox tab, or switch this sandbox back to this PC.",
            vm.missing().join("; ").trim_end_matches('.')
        )),
    }
}

#[allow(clippy::disallowed_methods)] // sync: a small settings file, callers use spawn_blocking
fn read_choices(file: &Path) -> Map<String, Value> {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn chosen_in(file: &Path, chat: &str) -> String {
    read_choices(file).get(chat).and_then(Value::as_str).unwrap_or_default().to_string()
}

#[allow(clippy::disallowed_methods)] // sync: a small settings file, callers use spawn_blocking
fn choose_in(file: &Path, chat: &str, id: &str) -> Result<(), String> {
    if chat.is_empty() {
        return Err(crate::sandbox::paths::NO_CHAT.to_string());
    }
    if !id.is_empty() && (id.len() > 16 || !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())) {
        return Err(format!("'{id}' is not an OS id: use 1 to 16 lowercase letters or digits, like ubuntu."));
    }
    // One change at a time: of two chats choosing at the same instant one lost its choice.
    // ponytail: no lock across processes; two Duckys choosing at the same instant still can.
    static CHANGING: Mutex<()> = Mutex::new(());
    let _one = CHANGING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut choices = read_choices(file);
    if id.is_empty() {
        choices.remove(chat);
    } else {
        choices.insert(chat.to_string(), Value::from(id));
    }
    if let Some(dir) = file.parent() {
        crate::sandbox::paths::private_base_first(dir)?;
        std::fs::create_dir_all(dir).map_err(|e| format!("Could not save the sandbox's OS choice: {e}"))?;
    }
    let part = file.with_extension("json.part");
    let text = serde_json::to_string_pretty(&Value::Object(choices)).map_err(|e| e.to_string())?;
    std::fs::write(&part, text)
        .and_then(|_| std::fs::rename(&part, file))
        .map_err(|e| format!("Could not save the sandbox's OS choice in {}: {e}", file.display()))
}

/// [`level`] off the async runtime.
pub async fn level_async() -> Level {
    match LEVEL.get() {
        Some(level) => level.clone(),
        None => tokio::task::spawn_blocking(|| level().clone())
            .await
            .unwrap_or_else(|e| Level::Missing(self_test_fix(&e.to_string()))),
    }
}

fn measure() -> Level {
    let Some(os) = Os::host() else { return Level::Missing(NO_WALLS_OS.to_string()) };
    let vm = VM_CHECK.get().map(|check| check()).unwrap_or_default();
    let env = std::env::var(ENV).ok();
    let dir = crate::sandbox::paths::root().join(".walls-probe");
    // The probe folder is under the sandbox base: a base that can't be made private is the answer.
    if let Err(refused) = crate::sandbox::paths::private_base_first(&dir) {
        return Level::Missing(refused);
    }
    let _ = std::fs::create_dir_all(&dir);
    let policy = probe_policy(&dir);
    let (probe, self_test) = match adapter_for(os) {
        Err(e) => (Err(e), Err("not run".to_string())),
        Ok(adapter) => {
            let probe = adapter.probe(&policy);
            let self_test = if probe.is_ok() { self_test(adapter, &dir, &policy) } else { Err("not run".into()) };
            (probe, self_test)
        }
    };
    // The person reads the fix; what the walls really said is kept here.
    for (what, failed) in [("probe", &probe), ("walled no-op", &self_test)] {
        if let Some(error) = failed.as_ref().err().filter(|error| error.as_str() != "not run") {
            tracing::warn!("sandbox walls: the {what} failed: {error}");
        }
    }
    let decide = |vm: &VmReq| level_from(os, &probe, &self_test, vm, env.as_deref());
    once_vm_answers(decide(&vm), &look_at_vm, &decide, VM_WAIT, VM_LOOK_AGAIN)
}

/// The rules of a sandbox holding only `dir` (what `policy_for` gives a temp folder): the
/// tightest real request MXC must accept.
pub fn probe_policy(dir: &Path) -> Policy {
    Policy {
        v: POLICY_VERSION,
        container: "ducky-walls-probe".into(),
        rw: vec![dir.to_path_buf()],
        ro: vec![],
        deny: vec![],
        list: vec![],
        egress: false,
        lan: false,
        loopback: Loopback::Closed,
        deny_ports: vec![],
        windows: false,
        env_keep: vec![],
        pidfile: None,
        trace: false,
    }
}

/// A program that does nothing and exits 0 on this OS.
pub fn no_op(os: Os, dir: &Path) -> CommandSpec {
    let (program, args) = match os {
        Os::Windows => {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            (PathBuf::from(root).join("System32").join("cmd.exe"), vec!["/d".into(), "/c".into(), "exit 0".into()])
        }
        Os::Mac | Os::Linux => {
            let t = ["/usr/bin/true", "/bin/true"].into_iter().find(|p| Path::new(p).exists()).unwrap_or("/usr/bin/true");
            (PathBuf::from(t), vec![])
        }
    };
    CommandSpec { program, args, cwd: dir.to_path_buf(), env: vec![] }
}

/// One walled no-op through the helper, within [`SELF_TEST_LIMIT`].
#[allow(clippy::disallowed_methods)] // sync: measuring the level blocks, callers use spawn_blocking (`level_async`)
fn self_test(adapter: &dyn Adapter, dir: &Path, policy: &Policy) -> Result<(), String> {
    let os = adapter.os();
    let wrap = adapter.wrap(&no_op(os, dir), &Inherit::default(), policy)?;
    let mut child = std::process::Command::new(&wrap.program)
        .args(&wrap.args)
        .envs(wrap.env.iter().map(|(k, v)| (k, v)))
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let start = Instant::now();
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => {
                let out = child.wait_with_output().map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string());
                return Err(match out {
                    Ok(text) if !text.is_empty() => text,
                    _ => format!("the walled no-op exited with {status}"),
                });
            }
            None if start.elapsed() >= SELF_TEST_LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("the walled no-op did not finish within {} s", SELF_TEST_LIMIT.as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::vm_ready;
    use super::*;

    const OK: Result<(), String> = Ok(());

    fn err(s: &str) -> Result<(), String> {
        Err(s.to_string())
    }

    fn choices_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-os-choice-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("sandbox-os.json")
    }

    #[test]
    fn no_choice_keeps_the_pcs_level() {
        let native = Level::Native("processcontainer");
        assert_eq!(level_for_choice(&native, "", &vm_ready()), native);
        let missing = Level::Missing("no walls".into());
        assert_eq!(level_for_choice(&missing, "", &VmReq::default()), missing);
        let file = choices_file("none");
        assert_eq!(chosen_in(&file, "chat-1"), "", "a missing file reads as no choice");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "not json").unwrap();
        assert_eq!(chosen_in(&file, "chat-1"), "", "an unreadable file reads as no choice");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn a_linux_choice_runs_in_the_vm_or_is_refused() {
        let chat = format!("level-choice-{}", crate::api::uuid4());
        assert_eq!(choose_os(&chat, "ubuntu"), Ok(()));
        assert_eq!(chosen_os(&chat), "ubuntu");
        assert_eq!(choose_os(&chat, ""), Ok(()));
        assert_eq!(chosen_os(&chat), "");
        // A saved choice, from this build or an earlier one: the box when the VM is ready, else
        // refused with the fix. Never the PC's own walls (`Native`).
        for pc in [Level::Native("processcontainer"), Level::Vm, Level::Missing("no walls".into())] {
            assert_eq!(level_for_choice(&pc, "ubuntu", &vm_ready()), Level::Vm, "{pc:?}");
            match level_for_choice(&pc, "ubuntu", &VmReq::default()) {
                Level::Missing(why) => assert!(why.contains("can't start") && why.contains("switch this sandbox back to this PC"), "{pc:?}: {why}"),
                other => panic!("{pc:?}: {other:?}"),
            }
        }
        assert_eq!(level_for_choice(&Level::Off, "ubuntu", &vm_ready()), Level::Off, "off stays off");
    }

    #[test]
    fn choosing_and_clearing_round_trips() {
        let file = choices_file("round-trip");
        choose_in(&file, "chat-1", "ubuntu").unwrap();
        choose_in(&file, "chat-2", "debian").unwrap();
        assert_eq!(chosen_in(&file, "chat-1"), "ubuntu");
        assert_eq!(chosen_in(&file, "chat-2"), "debian");
        choose_in(&file, "chat-1", "").unwrap();
        assert_eq!(chosen_in(&file, "chat-1"), "");
        assert_eq!(chosen_in(&file, "chat-2"), "debian", "clearing one chat keeps the others");
        assert!(!file.with_extension("json.part").exists(), "the temp file is renamed away");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn chats_that_choose_at_the_same_instant_all_keep_their_choice() {
        let file = choices_file("same-instant");
        let start = std::sync::Barrier::new(16);
        std::thread::scope(|threads| {
            for n in 0..16 {
                let (file, start) = (&file, &start);
                threads.spawn(move || {
                    start.wait();
                    choose_in(file, &format!("chat-{n}"), "ubuntu").unwrap();
                });
            }
        });
        assert_eq!(read_choices(&file).len(), 16);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn a_bad_id_is_refused() {
        let file = choices_file("bad-id");
        for bad in ["Ubuntu", "ubuntu-22", "../x", "a b", "seventeen-chars-x", "abcdefghijklmnopq"] {
            assert!(choose_in(&file, "chat-1", bad).is_err(), "{bad}");
        }
        assert!(choose_in(&file, "", "ubuntu").is_err(), "an empty chat is refused");
        assert!(!file.exists(), "a refused choice writes nothing");
        choose_in(&file, "chat-1", "abcdefghijklmnop").unwrap();
        assert_eq!(chosen_in(&file, "chat-1"), "abcdefghijklmnop");
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn a_pc_that_gets_its_vm_later_stops_being_missing() {
        static WORKING: OnceLock<Level> = OnceLock::new();
        static LAST: Last = Mutex::new(None);
        let checks = std::sync::atomic::AtomicUsize::new(0);
        // The connected VM check: not installed at first, ready on the second look.
        let measure = || {
            let vm = if checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 { VmReq::default() } else { vm_ready() };
            level_in(true, Os::Windows, &err("MXC: unsupported"), &OK, &vm, None)
        };
        let call = || level_with(&WORKING, &LAST, &measure, &|| false, Duration::ZERO, Instant::now());
        assert!(matches!(call(), Level::Missing(_)));
        assert_eq!(call(), &Level::Vm);
        assert_eq!(call(), &Level::Vm);
        assert_eq!(checks.load(std::sync::atomic::Ordering::SeqCst), 2, "a working level is not measured again");
    }

    /// A Ducky opened again while the one before it still switches the VM off: its first look gets
    /// no clear answer, and the person was told to turn on virtualization.
    #[test]
    fn a_vm_that_is_still_switching_off_is_waited_for_and_never_called_missing() {
        use crate::sandbox::vm::{engine::MachineState, req_from};
        let look_of = |state: MachineState| (req_from(Some(state.engine_state())), no_clear_answer(&state.engine_state()));
        let decide = |vm: &VmReq| level_in(true, Os::Linux, &err("no bubblewrap"), &err("not run"), vm, Some("vm"));
        // One unclear look by itself: refused, but it says nothing about virtualization.
        let first = || decide(&look_of(MachineState::Unknown).0);
        assert!(first().why().is_some_and(|why| why.contains("install Ducky's Linux VM") && !why.contains("virtualization")), "{:?}", first());
        let ms = Duration::from_millis;

        // It answers after a moment: the call goes on in the VM.
        for later in [MachineState::Stopped, MachineState::Ready] {
            let looks = std::cell::Cell::new(0);
            let look = || {
                looks.set(looks.get() + 1);
                look_of(if looks.get() < 3 { MachineState::Unknown } else { later.clone() })
            };
            assert_eq!(once_vm_answers(first(), &look, &decide, Duration::from_secs(60), ms(1)), Level::Vm);
            assert_eq!(looks.get(), 3);
        }

        // It goes on being unclear: refused, with one sentence and no set-up list.
        let unclear = || look_of(MachineState::Unknown);
        for limit in [Duration::ZERO, ms(5)] {
            assert_eq!(once_vm_answers(first(), &unclear, &decide, limit, ms(1)), Level::Missing(VM_BUSY.into()));
        }
        assert!(["virtualiz", "nstall", "ownload"].iter().all(|word| !VM_BUSY.contains(word)), "{VM_BUSY}");

        // A PC that really has no VM, or can't run one, keeps its list at once.
        let cannot = MachineState::Cannot { reason: "virtualization is turned off on this PC".into(), fix: "f".into() };
        for (state, word) in [(MachineState::NotSetUp, "install Ducky's Linux VM"), (cannot, "turn on virtualization")] {
            let got = once_vm_answers(first(), &|| look_of(state.clone()), &decide, Duration::from_secs(60), ms(1));
            assert!(got.why().is_some_and(|why| why.contains(word)), "{got:?}");
        }

        // Walls that work, and the refused switch, never look at the VM.
        let never = || -> (VmReq, bool) { panic!("looked at the VM") };
        for got in [Level::Native("bubblewrap"), Level::Vm, Level::Off, Level::Missing(OFF_REFUSED.into())] {
            assert_eq!(once_vm_answers(got.clone(), &never, &decide, Duration::ZERO, ms(1)), got);
        }
    }

    #[test]
    fn a_pc_without_walls_is_measured_less_and_less_often() {
        static WORKING: OnceLock<Level> = OnceLock::new();
        static LAST: Last = Mutex::new(None);
        let (measures, vm) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicBool::new(false));
        let measure = || {
            measures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if vm.load(std::sync::atomic::Ordering::SeqCst) { Level::Vm } else { Level::Missing(WINDOWS_NO_START.into()) }
        };
        let ready = || vm.load(std::sync::atomic::Ordering::SeqCst);
        let count = || measures.load(std::sync::atomic::Ordering::SeqCst);
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let ask = |seconds: u64| level_with(&WORKING, &LAST, &measure, &ready, RECHECK, at(seconds));
        // Asked every second for 25 minutes: measured at 0, then 5, 10, 20, 40 … s later, at most every 10 min.
        let mut measured_at = Vec::new();
        for second in 0..1500 {
            let before = count();
            ask(second);
            if count() > before {
                measured_at.push(second);
            }
        }
        assert_eq!(measured_at, [0, 5, 15, 35, 75, 155, 315, 635, 1235]);
        assert_eq!(backoff(RECHECK, 1), Duration::from_secs(5));
        assert_eq!(backoff(RECHECK, 4), Duration::from_secs(40));
        assert_eq!(backoff(RECHECK, 40), RECHECK_MAX);
        // The person's own recheck (first gap zero) measures at once, inside the back-off.
        let before = count();
        level_with(&WORKING, &LAST, &measure, &ready, Duration::ZERO, at(1500));
        assert_eq!(count(), before + 1);
        // Still inside the back-off, a VM that became ready is seen at the next look and kept.
        ask(1501);
        assert_eq!(count(), before + 1, "no measure: nothing changed");
        vm.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(ask(1507), &Level::Vm);
        assert_eq!(count(), before + 2);
    }

    #[test]
    fn a_working_level_is_measured_once() {
        static WORKING: OnceLock<Level> = OnceLock::new();
        static LAST: Last = Mutex::new(None);
        let runs = std::sync::atomic::AtomicUsize::new(0);
        let measure = || {
            runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Level::Native("processcontainer")
        };
        for _ in 0..3 {
            assert_eq!(level_with(&WORKING, &LAST, &measure, &|| false, Duration::ZERO, Instant::now()), &Level::Native("processcontainer"));
        }
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A Missing answer inside the recheck window is not measured again either.
        static WORKING2: OnceLock<Level> = OnceLock::new();
        static LAST2: Last = Mutex::new(None);
        let looks = std::sync::atomic::AtomicUsize::new(0);
        let missing = || {
            looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Level::Missing(WINDOWS_FIX.into())
        };
        let first = level_with(&WORKING2, &LAST2, &missing, &|| false, Duration::from_secs(3600), Instant::now());
        let second = level_with(&WORKING2, &LAST2, &missing, &|| false, Duration::from_secs(3600), Instant::now());
        assert!(std::ptr::eq(first, second));
        assert_eq!(looks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_supported_os_is_native_with_its_backend() {
        for (os, b) in [(Os::Windows, "processcontainer"), (Os::Mac, "seatbelt"), (Os::Linux, "bubblewrap")] {
            assert_eq!(level_in(true, os, &OK, &OK, &VmReq::default(), None), Level::Native(b));
            // A ready VM never wins over working native walls.
            assert_eq!(level_in(true, os, &OK, &OK, &vm_ready(), None), Level::Native(b));
        }
    }

    #[test]
    fn a_failed_probe_names_the_fix_per_os() {
        let none = VmReq::default();
        let probe = err("MXC: unsupported");
        // Windows: by this PC's build, whatever it is.
        assert_eq!(level_in(true, Os::Windows, &probe, &OK, &none, None), Level::Missing(probe_fix(Os::Windows, "MXC: unsupported")));
        assert_eq!(level_in(true, Os::Mac, &probe, &OK, &none, None), Level::Missing(MACOS_FIX.into()));
        let linux = err("Install bubblewrap: sudo apt install bubblewrap");
        assert_eq!(
            level_in(true, Os::Linux, &linux, &OK, &none, None),
            Level::Missing("Install bubblewrap: sudo apt install bubblewrap".into())
        );
        assert_eq!(
            WINDOWS_FIX,
            "Install the latest Windows 11 update (the walls need build 26100.9278 or newer), or turn on WSL."
        );
        assert_eq!(MACOS_FIX, "The walls need macOS 15 or newer.");
    }

    #[test]
    fn a_new_enough_windows_tells_the_probes_own_reason() {
        // An old or unread build: the update, word for word.
        for old in [Some((22631, 4000)), Some((26100, 9277)), None] {
            assert_eq!(probe_fix_on(Os::Windows, "feature not present", old), WINDOWS_FIX, "{old:?}");
        }
        // New enough (a Server 2025 runner was 26100.33828): an update can't help, so it isn't asked for.
        for new in [(26100, 9278), (26100, 33828), (26200, 1)] {
            let why = probe_fix_on(Os::Windows, " feature not present. ", Some(new));
            assert_eq!(why, "This Windows can't start the walls: feature not present. Turn on WSL to use Ducky's Linux VM instead.", "{new:?}");
            assert!(!why.contains("Install the latest Windows 11 update"));
        }
        // The build never changes another OS's fix, and never makes a failed probe anything but Missing.
        assert_eq!(probe_fix_on(Os::Mac, "x", Some((26100, 33828))), MACOS_FIX);
        assert_eq!(probe_fix_on(Os::Linux, " Install bubblewrap ", Some((26100, 33828))), "Install bubblewrap");
        assert!(matches!(level_in(true, Os::Windows, &err("x"), &OK, &VmReq::default(), None), Level::Missing(_)));
        assert_eq!(level_in(true, Os::Windows, &err("x"), &OK, &vm_ready(), None), Level::Vm);
        if cfg!(windows) {
            assert!(windows_build().is_some_and(|(build, _)| build >= 10240), "this PC's build is read");
        }
    }

    #[test]
    fn a_failed_self_test_is_missing_not_native() {
        let got = level_in(true, Os::Mac, &OK, &err("access denied"), &VmReq::default(), None);
        assert_eq!(got, Level::Missing("The walls did not start: access denied.".into()));
        // Windows' reason is a raw code: one plain sentence first, the code kept, no promised fix.
        let raw = "sandbox walls: backend_error: CreateProcessSecurityEnvironment failed (HRESULT = 0x8007000A)";
        let Level::Missing(why) = level_in(true, Os::Windows, &OK, &err(raw), &VmReq::default(), None) else { panic!("never native") };
        assert_eq!(why, format!("Windows could not start the sandbox walls on this PC. The walls did not start: {raw}."));
        assert!(!why.to_lowercase().contains("restart"));
        assert_eq!(self_test_fix("timed out."), "The walls did not start: timed out.");
    }

    #[test]
    fn a_refused_user_namespace_is_missing_with_the_apparmor_fix() {
        // What Ubuntu 24.04 answers while `unshare` has no rule: never Native, whatever the probe said.
        let refused = err("Bubblewrap: user namespace startup exited (exit status: 1): unshare: write failed /proc/self/uid_map: Operation not permitted");
        let got = level_in(true, Os::Linux, &OK, &refused, &VmReq::default(), None);
        assert_eq!(got, Level::Missing(super::super::linux::ALLOW_APPARMOR.into()));
        // The panel offers its AppArmor button for a reason that names it.
        assert!(got.why().is_some_and(|why| why.to_lowercase().contains("apparmor")));
        // Another OS, or another failure, keeps the self-test's own words.
        assert_eq!(level_in(true, Os::Mac, &OK, &refused, &VmReq::default(), None), Level::Missing(self_test_fix(refused.as_ref().unwrap_err())));
        assert_eq!(level_in(true, Os::Linux, &OK, &err("boom"), &VmReq::default(), None), Level::Missing("The walls did not start: boom.".into()));
    }

    /// What GitHub's Ubuntu 24.04 runners (x64 and arm64) answered through the helper, word for
    /// word, with no Ducky rule loaded and with only the bwrap rule loaded.
    const RUNNER_UID_MAP: &str = "exit Some(125): sandbox walls: backend_error: Bubblewrap: user namespace startup exited during startup (exit status: 1): stderr: unshare: write failed /proc/self/uid_map: Operation not permitted. If unshare was refused, check AppArmor's kernel.apparmor_restrict_unprivileged_userns setting and the kernel.unprivileged_userns_clone and user.max_user_namespaces limits";

    #[test]
    fn the_runners_uid_map_refusal_is_the_apparmor_fix_in_every_text() {
        let fix = super::super::linux::ALLOW_APPARMOR;
        // The walled no-op: the level's reason and `start_fix` (what the live case compares) agree.
        assert_eq!(start_fix(Os::Linux, RUNNER_UID_MAP), fix);
        assert_eq!(level_in(true, Os::Linux, &OK, &err(RUNNER_UID_MAP), &VmReq::default(), None), Level::Missing(fix.into()));
        // The probe, should MXC's own check meet the refusal first.
        assert_eq!(probe_fix_on(Os::Linux, RUNNER_UID_MAP, None), fix);
        assert_eq!(level_in(true, Os::Linux, &err(RUNNER_UID_MAP), &err("not run"), &VmReq::default(), None), Level::Missing(fix.into()));
        // None of MXC's words reach the person.
        for raw in ["uid_map", "exit Some", "unshare", "backend_error"] {
            assert!(!start_fix(Os::Linux, RUNNER_UID_MAP).contains(raw) && !probe_fix_on(Os::Linux, RUNNER_UID_MAP, None).contains(raw), "{raw}");
        }
        // With the starter and both rules in place both pass: Native, no reason.
        assert_eq!(level_in(true, Os::Linux, &OK, &OK, &VmReq::default(), None), Level::Native("bubblewrap"));
        // A Linux PC without slirp4netns (WSL Ubuntu 24.04, word for word): the package, not MXC's text.
        let no_slirp = "exit Some(125): sandbox walls: backend_error: Bubblewrap: network.egress requires 'slirp4netns', which was not found on PATH or in /usr/local/sbin, /usr/local/bin, /usr/sbin, /usr/bin, /sbin, /bin. Install it or use ruleless network.egress.default='deny'.";
        assert_eq!(linux_fix(no_slirp, "ID=ubuntu\nID_LIKE=debian\n").as_deref(), Some("Install slirp4netns and iptables: sudo apt install slirp4netns iptables"));
        assert!(start_fix(Os::Linux, no_slirp).starts_with("Install ") && !start_fix(Os::Linux, no_slirp).contains("backend_error"));
        assert_eq!(linux_fix("boom", "ID=ubuntu\n"), None, "an unknown error keeps its own words");
        // Only Linux: the same words on another OS stay that OS's own text.
        assert_eq!(start_fix(Os::Mac, RUNNER_UID_MAP), self_test_fix(RUNNER_UID_MAP));
        assert!(start_fix(Os::Windows, RUNNER_UID_MAP).starts_with(WINDOWS_NO_START));
    }

    #[test]
    fn the_vm_is_used_only_when_native_is_not() {
        assert_eq!(level_in(true, Os::Linux, &err("no userns"), &OK, &vm_ready(), None), Level::Vm);
        assert_eq!(level_in(true, Os::Mac, &OK, &err("boom"), &vm_ready(), None), Level::Vm);
        assert_eq!(level_in(true, Os::Mac, &OK, &OK, &vm_ready(), None), Level::Native("seatbelt"));
        let half = VmReq { image: false, ..vm_ready() };
        assert!(matches!(level_in(true, Os::Linux, &err("no userns"), &OK, &half, None), Level::Missing(_)));
    }

    #[test]
    fn production_refuses_off_and_can_force_a_vm() {
        assert_eq!(level_in(true, Os::Windows, &OK, &OK, &vm_ready(), Some("off")), Level::Missing(OFF_REFUSED.into()));
        assert_eq!(level_in(false, Os::Windows, &OK, &OK, &vm_ready(), Some("OFF")), Level::Off);
        assert_eq!(level_in(true, Os::Windows, &OK, &OK, &vm_ready(), Some("vm")), Level::Vm);
        match level_in(true, Os::Windows, &OK, &OK, &VmReq::default(), Some("vm")) {
            Level::Missing(why) => assert!(why.contains("install Ducky's Linux VM"), "{why}"),
            other => panic!("expected Missing, got {other:?}"),
        }
        // Any other value is the normal choice.
        assert_eq!(level_in(true, Os::Linux, &OK, &OK, &VmReq::default(), Some("auto")), Level::Native("bubblewrap"));
    }

    #[test]
    fn open_and_status_say_how_the_sandbox_is_walled() {
        let mut open = serde_json::json!({"ok": true, "path": "/sbx"});
        add_walls(&mut open, &Level::Native("processcontainer"));
        assert_eq!(open["walls"], "native");
        assert_eq!(open["walls_backend"], "processcontainer");
        assert!(open.get("walls_why").is_none());
        assert_eq!(open["ok"], true);

        let vm = walls_fields(&Level::Vm);
        assert_eq!(vm["walls"], "vm");
        assert!(!vm.contains_key("walls_why"));

        let missing = walls_fields(&Level::Missing(MACOS_FIX.into()));
        assert_eq!(missing["walls"], false);
        assert_eq!(missing["walls_backend"], Value::Null);
        assert_eq!(missing["walls_why"], MACOS_FIX);

        assert_eq!(walls_fields(&Level::Off)["walls"], false);
        assert_eq!(Level::Native("seatbelt").to_select(), super::super::Level::Native);
    }

    /// MXC's bubblewrap backend starts a ruleless outbound deny with `bwrap` alone, and anything
    /// with rules or open outbound behind a user namespace that util-linux `unshare` makes.
    /// A probe in the first shape would answer Native on a PC where no real walled run starts
    /// (Ubuntu 24.04+ with an AppArmor rule for `bwrap` only).
    #[test]
    fn the_linux_probe_starts_in_the_network_mode_a_walled_run_uses() {
        use super::super::linux::linux_rules;
        use super::super::policy::request;
        use mxc_sdk::v1::NetworkAction;
        let dir = Path::new("/sbx/.walls-probe");
        let behind_unshare = |policy: &Policy| {
            let egress = request(Os::Linux, policy, &no_op(Os::Linux, dir)).unwrap().network.unwrap().egress.unwrap();
            matches!(egress.default, Some(NetworkAction::Allow)) || egress.deny.is_some() || egress.allow.is_some()
        };
        assert!(behind_unshare(&linux_rules(Path::new("/sbx"), Path::new("/home/p"), &[], "ducky-sbx-c1")), "a walled run");
        assert!(behind_unshare(&probe_policy(dir)), "the probe");
    }

    #[test]
    fn the_probe_asks_for_real_rules_and_a_real_no_op() {
        let dir = Path::new("/sbx/.walls-probe");
        let p = probe_policy(dir);
        assert!(p.check_version().is_ok());
        assert_eq!(p.rw, vec![dir.to_path_buf()]);
        assert!(!p.egress && p.loopback == Loopback::Closed);
        for os in [Os::Windows, Os::Mac, Os::Linux] {
            let c = no_op(os, dir);
            assert_eq!(c.cwd, dir);
            // By each OS's own spelling: a Windows host does not call `/usr/bin/true` absolute, nor a Unix host `C:\...`.
            let program = c.program.to_string_lossy();
            assert!(if os == Os::Windows { program.ends_with("cmd.exe") && c.program.parent().is_some() } else { program.starts_with('/') }, "{os:?}: {program}");
        }
    }
}
