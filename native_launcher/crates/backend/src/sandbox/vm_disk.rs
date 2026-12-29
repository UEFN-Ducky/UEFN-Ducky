//! The VM disk's size, use and slack.
//!
//! Three numbers: `size` is the most the disk may hold (`df` inside the machine; a WSL disk
//! nobody resized says about 1 TB), `used` is what its files take, `file` is what the disk
//! file takes on this PC. The file grows and does not shrink by itself: `file - used` is the
//! slack a shrink can give back.
//!
//! A change of the disk stops Ducky's machine (never another distro, never all of WSL), works
//! on its own thread and starts the machine and its containers again; the tab follows it
//! through `job` in the `read` answer.
//!
//! Disk work: everything but [`tab`] blocks.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use super::vm::engine::{self, EngineCmd, Os, PodmanDriver};
use super::vm::{EngineState, VmError};
use crate::api::Api;

type Fields = Map<String, Value>;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
/// The sizes a person may choose.
const MIN_GB: u32 = 10;
const MAX_GB: u32 = 2048;
/// The setting that holds the choice; 0 = Ducky's own size.
const SETTING: &str = "sandbox_vm_disk_gb";

/// The tab's calls; `name` is the panel method.
pub async fn tab(api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Ok(saved) = crate::api::settings::load(&api).await {
        apply_setting(saved.get(SETTING).as_f64().unwrap_or(0.0) as u32);
    }
    let blocking = |work: fn() -> Value| async move { tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None)) };
    match args.get("action").and_then(Value::as_str).unwrap_or_default() {
        "" | "read" => blocking(read_answer).await,
        "resize" => resize(api, args.get("gb").and_then(Value::as_f64).unwrap_or(0.0) as u32).await,
        "shrink" => shrink().await,
        _ => unsupported(name),
    }
}

/// The saved choice as last read; 0 = none.
static CHOSEN_GB: AtomicU32 = AtomicU32::new(0);

/// Use the saved `sandbox_vm_disk_gb` from now on (start-up, and after each save).
pub fn apply_setting(gb: u32) {
    CHOSEN_GB.store(gb, Ordering::Relaxed);
}

/// The disk size for a new machine.
pub fn size_gb() -> u32 {
    chosen_or_own(CHOSEN_GB.load(Ordering::Relaxed))
}

fn chosen_or_own(gb: u32) -> u32 {
    if gb == 0 { super::vm::windows::DISK_GB } else { gb.clamp(MIN_GB, MAX_GB) }
}

// ---------------------------------------------------------------- the reading

/// One look at the disk, in bytes. None = unknown, never 0.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    /// The most the disk may hold, as the machine sees it.
    pub size: Option<u64>,
    /// What the files on it take.
    pub used: Option<u64>,
    /// What the disk file takes on this PC.
    pub file: Option<u64>,
    /// Unix seconds of the look.
    pub at: f64,
}

impl Reading {
    /// What a shrink can give back. Unknown when either side is.
    pub fn slack(&self) -> Option<u64> {
        Some(self.file?.saturating_sub(self.used?))
    }

    fn saved(&self) -> Value {
        json!({"size": self.size, "used": self.used, "file": self.file, "at": self.at})
    }

    fn from_saved(v: &Value) -> Option<Self> {
        let n = |key: &str| v.get(key).and_then(Value::as_u64);
        Some(Reading { size: n("size"), used: n("used"), file: n("file"), at: v.get("at")?.as_f64()? })
    }

    /// The tab's figures. An unknown one is null.
    fn shown(&self, live: bool) -> Value {
        let mb = |bytes: Option<u64>| bytes.map(|b| b / MIB);
        json!({"size_mb": mb(self.size), "used_mb": mb(self.used), "file_mb": mb(self.file), "slack_mb": mb(self.slack()),
               "measured_at": (self.at > 0.0).then_some(self.at), "live": live})
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

/// `(size, used)` in bytes from `df -B1 -P /`: the row after the header.
fn parse_df(said: &str) -> Option<(u64, u64)> {
    let row: Vec<&str> = said.lines().skip_while(|line| !line.trim_start().starts_with("Filesystem")).nth(1)?.split_whitespace().collect();
    let (size, used) = (row.get(1)?.parse().ok()?, row.get(2)?.parse().ok()?);
    (size > 0).then_some((size, used))
}

/// The program that reaches the machine: `podman machine ...` on Windows, `limactl` elsewhere.
fn machine_tool(driver: &PodmanDriver) -> EngineCmd {
    if driver.os.lima() {
        return engine::limactl(&driver.paths);
    }
    let mut cmd = engine::podman(driver.os, &driver.paths, &driver.machine);
    // `podman machine ...` calls take no connection.
    cmd.env.retain(|(key, _)| key != "CONTAINER_CONNECTION");
    cmd
}

/// The arguments that run `script` in the machine, as root when asked.
fn guest_args(os: Os, machine: &str, root: bool, script: &str) -> Vec<String> {
    let mut args: Vec<&str> = if os.lima() { vec!["shell", "--workdir", "/", machine] } else { vec!["machine", "ssh", machine] };
    if root {
        args.push("sudo");
    }
    args.extend(["sh", "-c"]);
    let mut args: Vec<String> = args.into_iter().map(String::from).collect();
    // ssh joins its arguments into one remote command line: there the script travels quoted.
    args.push(if os.lima() { script.to_string() } else { super::wsl::quote(script) });
    args
}

/// Runs a program to its end: what it printed, or why it failed.
fn run(cmd: std::process::Command, limit: Duration) -> Result<String, String> {
    let program = Path::new(cmd.get_program()).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let command = format!("{program} {}", cmd.get_args().next().unwrap_or_default().to_string_lossy());
    let (ran, code) = engine::run_with_code(cmd, limit).map_err(|error| error.to_string())?;
    if ran.ok {
        return Ok(ran.stdout);
    }
    Err(failure(command.trim(), code, &format!("{}\n{}", ran.stderr, ran.stdout)))
}

/// Why `command` failed: what it printed and its exit code.
fn failure(command: &str, code: Option<i32>, printed: &str) -> String {
    use super::vm::said;
    match (said::in_order(printed, 600), code) {
        (said, Some(code)) if !said.is_empty() => format!("{} (exit code {code})", said.trim_end_matches('.')),
        (said, code) => said::or_exit_code(said, command, code),
    }
}

/// `script` in a machine that runs already. A stopped one answers an error and stays stopped.
fn guest(driver: &PodmanDriver, root: bool, script: &str, limit: Duration) -> Result<String, String> {
    run(machine_tool(driver).command(&guest_args(driver.os, &driver.machine, root, script)), limit)
}

/// Where Windows has the WSL distro `name` (`HKCU\...\Lxss\{id}`: `BasePath`).
fn distro_base(name: &str) -> Option<PathBuf> {
    super::vm::start_menu::registered()?.into_iter().find(|distro| distro.name.eq_ignore_ascii_case(name))?.base
}

/// Podman's name for Ducky's machine among the WSL distros.
fn distro(machine: &str) -> String {
    format!("podman-{machine}")
}

/// Lima's names for an instance's disk (2.3.1: `disk`; before: `diffdisk` over `basedisk`).
pub(super) const LIMA_DISKS: &[&str] = &["disk", "diffdisk", "basedisk"];

/// What this machine's own disk file takes on this PC (the cluster's machine is not counted).
fn file_bytes(driver: &PodmanDriver) -> Option<u64> {
    if driver.os.lima() {
        return super::storage::disk_files_bytes(&driver.paths.lima_home.join(&driver.machine), &[], LIMA_DISKS);
    }
    Some(std::fs::metadata(distro_base(&distro(&driver.machine))?.join("ext4.vhdx")).ok()?.len())
}

/// Looks at a machine that runs, and keeps the answer for when it sleeps. Starts nothing.
pub(super) fn measure(driver: &PodmanDriver) -> Reading {
    let inside = guest(driver, false, "df -B1 -P /", engine::CALL_LIMIT).ok().and_then(|said| parse_df(&said));
    let reading = Reading { size: inside.map(|(size, _)| size), used: inside.map(|(_, used)| used), file: file_bytes(driver), at: now() };
    keep(&kept_path(), &reading);
    reading
}

/// The last look, outside every sandbox.
fn kept_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-vm-disk.json")
}

/// Keeps a look that saw inside the machine; a failed one never replaces a good one.
fn keep(path: &Path, reading: &Reading) {
    if reading.used.is_some() {
        let _ = std::fs::write(path, reading.saved().to_string());
    }
}

fn last(path: &Path) -> Option<Reading> {
    Reading::from_saved(&serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?)
}

/// The disk now when the machine runs (`true`), else as last seen, with that look's time.
fn reading(state: Option<EngineState>, look: impl FnOnce() -> Reading, kept: &Path) -> (Reading, bool) {
    if state == Some(EngineState::Ready) {
        let seen = look();
        if seen.used.is_some() {
            return (seen, true);
        }
    }
    (last(kept).unwrap_or_default(), false)
}

/// The shared machine's disk: this whole module is about that one. An own machine's goes with it.
fn read_now() -> (Reading, bool) {
    let state = super::vm::production().map(|engine| engine.state());
    reading(state, || measure(&PodmanDriver::for_this_ducky()), &kept_path())
}

/// `sandbox_vm_disk("read")`: `{ok, disk, containers, shrink_stops, setting_gb, min_gb, max_gb,
/// job}`. `containers` are the ones a change stops for a moment (`shrink_stops` false: giving
/// space back stops nothing here). While a change runs the machine is left alone: the figures
/// are the last look's.
fn read_answer() -> Value {
    let running = job().as_ref().is_some_and(|j| j.running);
    if !running {
        // What still fails is said by the next start of the VM; a look only tries.
        let _ = recover();
    }
    let (seen, live) = if running { (last(&kept_path()).unwrap_or_default(), false) } else { read_now() };
    let containers = if live { running_containers() } else { Vec::new() };
    json!({"ok": true, "disk": seen.shown(live), "containers": containers, "shrink_stops": !Os::current().lima(), "setting_gb": size_gb(),
           "min_gb": smallest_gb(Os::current(), &seen, size_gb()), "max_gb": MAX_GB, "job": job().map(|j| j.shown())})
}

/// The running containers' names. Empty when the machine doesn't run or can't say.
fn running_containers() -> Vec<String> {
    let said = super::vm::podman_quiet_output(&super::vm::Machine::Shared, &["ps", "--format", "{{.Names}}"].map(String::from)).unwrap_or_default();
    String::from_utf8_lossy(&said).lines().map(str::trim).filter(|name| !name.is_empty()).map(String::from).collect()
}

// ---------------------------------------------------------------- the running change

/// The one change of the disk under way, or how the last one ended.
#[derive(Clone, Debug, PartialEq)]
struct Job {
    /// `resize` or `shrink`.
    what: &'static str,
    step: String,
    running: bool,
    error: Option<String>,
    note: Option<String>,
}

impl Job {
    fn shown(&self) -> Value {
        json!({"what": self.what, "step": self.step, "running": self.running, "error": self.error, "note": self.note})
    }
}

static JOB: Mutex<Option<Job>> = Mutex::new(None);
/// The machine must stay down: its disk is being changed.
static HELD_DOWN: AtomicBool = AtomicBool::new(false);

fn job() -> Option<Job> {
    JOB.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn step(text: &str) {
    if let Some(job) = JOB.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
        job.step = text.to_string();
    }
}

/// For the engine, before each start of the machine: refused while its disk is being changed.
/// Puts right what a change left when Ducky ended in the middle of it, and refuses while the
/// old disk is not back: a machine started then would be a new, empty one.
pub fn before_start() -> Result<(), String> {
    if HELD_DOWN.load(Ordering::SeqCst) {
        return Err("The Linux VM's disk is being changed; it starts again by itself in a few minutes.".into());
    }
    recover()
}

/// Takes the one place for a change. Dropped without [`Running::end`] (a panic), it ends the
/// job as failed, so the tab never waits for ever.
struct Running {
    ended: bool,
}

impl Running {
    fn begin(what: &'static str) -> Option<Running> {
        let mut slot = JOB.lock().unwrap_or_else(|p| p.into_inner());
        if slot.as_ref().is_some_and(|j| j.running) {
            return None;
        }
        *slot = Some(Job { what, step: "Starting".into(), running: true, error: None, note: None });
        Some(Running { ended: false })
    }

    fn end(mut self, how: Result<String, String>) {
        self.finish(how);
    }

    fn finish(&mut self, how: Result<String, String>) {
        self.ended = true;
        HELD_DOWN.store(false, Ordering::SeqCst);
        if let Some(job) = JOB.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            job.running = false;
            match how {
                Ok(note) => job.note = Some(note),
                Err(error) => job.error = Some(error),
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.ended {
            self.finish(Err("The change stopped unexpectedly. Start the Linux VM to see whether it still works.".into()));
        }
    }
}

fn already_running() -> Value {
    refusal("busy", "The disk is already being changed.".into(), Some("Wait until it is done."))
}

/// Ducky's machine, as a change of its disk drives it. A fake in tests.
trait Machine {
    fn stop(&self) -> Result<(), String>;
    /// Starts it and waits until it is ready.
    fn start(&self) -> Result<(), String>;
    fn look(&self) -> Reading;
    /// The machine is stopped.
    fn set_size(&self, gb: u32) -> Result<(), String>;
    /// Its volumes and images by name and id: what must be there again after a fresh disk.
    fn contents(&self) -> Result<Vec<String>, String>;
    /// Tells the disk which blocks no file uses any more.
    fn trim(&self) -> Result<(), String>;
}

/// The real machine. `runtime` runs the few async reads from the change's own thread.
struct Live {
    driver: PodmanDriver,
    runtime: tokio::runtime::Handle,
}

impl Live {
    fn here() -> Live {
        Live { driver: PodmanDriver::for_this_ducky(), runtime: tokio::runtime::Handle::current() }
    }

    /// The person's distros that run now.
    fn other_distros(&self) -> Vec<String> {
        let own = distro(&self.driver.machine);
        self.runtime.block_on(super::wsl::running_distros()).into_iter().filter(|name| !name.eq_ignore_ascii_case(&own)).collect()
    }

    /// Before anything is stopped: Ducky's own cluster machine would keep the disk open too.
    fn make_way(&self) -> Result<(), String> {
        super::vm::cluster::make_way(&self.other_distros()).map_err(|why| format!("Nothing was changed: {why}"))
    }
}

/// Time limit of one disk command: a check of a large disk reads all of it.
const DISK_LIMIT: Duration = Duration::from_secs(60 * 60);

impl Machine for Live {
    fn stop(&self) -> Result<(), String> {
        HELD_DOWN.store(true, Ordering::SeqCst);
        engine::global().stop_for_person().map(drop).map_err(|error| error.to_string())
    }

    fn start(&self) -> Result<(), String> {
        HELD_DOWN.store(false, Ordering::SeqCst);
        let until = Instant::now() + super::slow_vm::patience(super::vm::JOB_WAKE_WAIT);
        loop {
            match super::vm::vm().ready_blocking() {
                Ok(()) => return Ok(()),
                // Still starting past the engine's patience.
                Err(VmError::Refused { fix, .. }) if fix == engine::TRY_AGAIN && Instant::now() < until => std::thread::sleep(Duration::from_secs(2)),
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    fn look(&self) -> Reading {
        measure(&self.driver)
    }

    fn set_size(&self, gb: u32) -> Result<(), String> {
        if self.driver.os.lima() {
            // Lima grows the disk itself at the next start.
            let args = lima_size_args(&self.driver.machine, gb);
            return run(engine::limactl(&self.driver.paths).command(&args), engine::CALL_LIMIT).map(drop);
        }
        let args = wsl_size_args(&self.driver.machine, gb);
        let until = Instant::now() + Duration::from_secs(90);
        loop {
            let Err(error) = wsl_command(&args.each_ref().map(String::as_str)) else { return Ok(()) };
            let others = self.other_distros();
            // With nobody else running, WSL's own VM ends in a minute and lets go of the disk.
            if !held(&error) || !others.is_empty() || Instant::now() >= until {
                return Err(in_use(error, &others));
            }
            std::thread::sleep(Duration::from_secs(3));
        }
    }

    fn contents(&self) -> Result<Vec<String>, String> {
        let mut all = Vec::new();
        for (kind, args) in [("volume", &["volume", "ls", "--quiet"][..]), ("image", &["image", "ls", "--quiet", "--no-trunc"][..])] {
            let said = super::vm::podman_quiet_output(&super::vm::Machine::Shared, &args.iter().map(|a| a.to_string()).collect::<Vec<_>>())?;
            all.extend(String::from_utf8_lossy(&said).lines().map(str::trim).filter(|l| !l.is_empty()).map(|l| format!("{kind} {l}")));
        }
        Ok(all)
    }

    fn trim(&self) -> Result<(), String> {
        guest(&self.driver, true, "fstrim -v /", DISK_LIMIT).map(drop).map_err(no_trim)
    }
}

/// `fstrim`'s refusal in words: whether a virtual disk hands blocks back is up to what runs the
/// VM (macOS' own on a Mac).
fn no_trim(error: String) -> String {
    if error.contains("not supported") {
        return "This PC's virtual disk can't hand unused space back. Nothing was changed; the VM uses that space again for new files.".into();
    }
    error
}

fn wsl_size_args(machine: &str, gb: u32) -> [String; 4] {
    ["--manage".into(), distro(machine), "--resize".into(), format!("{gb}GB")]
}

fn lima_size_args(machine: &str, gb: u32) -> Vec<String> {
    vec!["edit".into(), "--tty=false".into(), format!("--disk={gb}"), machine.into()]
}

/// Whether a refusal says that somebody has the disk open. Windows says 32 in any language.
fn held(error: &str) -> bool {
    let said = error.to_ascii_lowercase();
    ["not_stopped", "not stopped", "0x8004032d", "sharing_violation", "os error 32", "in use", "being used", "--shutdown"].iter().any(|word| said.contains(word))
}

/// WSL's refusal, with the way out when other distros hold it. Ducky never stops one itself.
pub(crate) fn in_use(error: String, others: &[String]) -> String {
    if !held(&error) || others.is_empty() {
        return error;
    }
    format!("WSL can't change the disk while your other Linux distros run: {}. Close them (wsl --terminate <name>), then try again. WSL said: {error}", others.join(", "))
}

// ---------------------------------------------------------------- the size

/// `wsl --manage --resize` came with this WSL.
const RESIZE_MIN: (u32, u32, u32) = (2, 5, 0);

/// The smallest size the disk can get. Unknown use: unknown. A Lima disk only grows.
fn smallest_gb(os: Os, seen: &Reading, now_gb: u32) -> Option<u32> {
    let used = u32::try_from(seen.used? / GIB + 1).ok()?.max(MIN_GB);
    if !os.lima() {
        return Some(used);
    }
    let size = seen.size.map_or(0, |size| u32::try_from(size.div_ceil(GIB)).unwrap_or(u32::MAX));
    Some(used.max(now_gb).max(size))
}

fn gb_text(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / GIB as f64)
}

/// Why the disk can't get `gb`; nothing was stopped yet.
fn size_refusal(os: Os, gb: u32, seen: &Reading, now_gb: u32, wsl: Option<(u32, u32, u32)>) -> Option<Value> {
    if !(MIN_GB..=MAX_GB).contains(&gb) {
        return Some(refusal("invalid", format!("The disk can be {MIN_GB} to {MAX_GB} GB."), None));
    }
    if os == Os::Windows && wsl.is_none_or(|v| v < RESIZE_MIN) {
        let has = wsl.map_or("an older one".to_string(), |(a, b, c)| format!("{a}.{b}.{c}"));
        return Some(refusal("wsl_old", format!("Changing the disk's size needs WSL 2.5 or newer; this PC has {has}."), Some("Press Update WSL, then try again.")));
    }
    let (Some(used), Some(least)) = (seen.used, smallest_gb(os, seen, now_gb)) else {
        return Some(refusal("unknown_size", "Ducky hasn't seen yet how much of the disk is used.".into(), Some("Start the Linux VM once, then try again.")));
    };
    if u64::from(gb) * GIB <= used {
        return Some(refusal("too_small", format!("{} are used on the disk, so {gb} GB is too small.", gb_text(used)), Some("Choose a larger size, or clean up first.")));
    }
    (gb < least).then(|| refusal("only_grows", format!("This disk can only grow: {least} GB or more."), None))
}

/// Gives the disk `gb`. A machine that doesn't start on the new size gets `before` back.
fn resize_with(machine: &dyn Machine, gb: u32, before: u32) -> Result<Reading, String> {
    step("Stopping the Linux VM");
    if let Err(why) = machine.stop() {
        // It may be half down: bring it back as it was.
        let _ = machine.start();
        return Err(why);
    }
    step("Changing the disk's size");
    if let Err(why) = machine.set_size(gb) {
        step("Starting the Linux VM");
        return Err(with_start(why, machine.start()));
    }
    step("Starting the Linux VM");
    if let Err(why) = machine.start() {
        step("Going back to the size before");
        let back = machine.stop().and_then(|()| machine.set_size(before)).and_then(|()| machine.start());
        return Err(with_start(format!("The Linux VM didn't start with {gb} GB: {why}"), back));
    }
    let seen = machine.look();
    // A file system keeps some of its disk for itself, and Lima's has boot partitions beside it.
    match seen.size {
        Some(size) if size < u64::from(gb) * GIB / 10 * 8 => Err(format!("The disk was set to {gb} GB, but the Linux VM still sees {}.", gb_text(size))),
        _ => Ok(seen),
    }
}

/// `why`, and that the machine is down when the start after it failed too.
fn with_start(why: String, started: Result<(), String>) -> String {
    match started {
        Ok(()) => why,
        Err(error) => format!("{why} The Linux VM is not running now: {error}"),
    }
}

/// Starts the containers that ran before; answers the sentence for the ones that didn't.
fn start_again(names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    step("Starting the containers");
    let failed: Vec<&str> = names.iter().filter(|name| super::vm::podman_quiet(&super::vm::Machine::Shared, &["start".to_string(), name.to_string()]).is_err()).map(String::as_str).collect();
    (!failed.is_empty()).then(|| format!("Not started again: {}.", failed.join(", ")))
}

fn joined(first: String, more: Option<String>) -> String {
    more.map_or(first.clone(), |more| format!("{first} {more}"))
}

async fn save_choice(api: &Api, gb: u32) -> Result<(), String> {
    use crate::tools::panel::settings_schema::{coerce, save, validate};
    let mut after = Map::new();
    after.insert(SETTING.into(), coerce(SETTING, &json!(gb))?);
    validate(&mut after)?;
    save(api, &after).await?;
    apply_setting(gb);
    Ok(())
}

/// `sandbox_vm_disk("resize", gb)`: refused at once, or started: `{ok, started}`. Without a
/// machine only the choice is saved, for the one Ducky makes later.
async fn resize(api: Arc<Api>, gb: u32) -> Value {
    let os = Os::current();
    let looked = tokio::task::spawn_blocking(|| {
        let made = super::vm::production().is_some_and(|engine| engine.state() != EngineState::Absent);
        made.then(|| read_now().0)
    });
    let seen = match looked.await {
        Ok(seen) => seen,
        Err(error) => return refusal("unknown", error.to_string(), None),
    };
    let Some(seen) = seen else {
        if !(MIN_GB..=MAX_GB).contains(&gb) {
            return refusal("invalid", format!("The disk can be {MIN_GB} to {MAX_GB} GB."), None);
        }
        return match save_choice(&api, gb).await {
            Ok(()) => json!({"ok": true, "started": false, "note": "Saved. The Linux VM gets this size when Ducky makes it."}),
            Err(error) => refusal("unknown", error, None),
        };
    };
    let now_gb = size_gb();
    if let Some(no) = size_refusal(os, gb, &seen, now_gb, super::wsl::version().await) {
        return no;
    }
    // What a failed start goes back to: WSL's own ceiling is not the setting.
    let before = if os.lima() { now_gb } else { seen.size.map_or(now_gb, |size| u32::try_from(size.div_ceil(GIB)).unwrap_or(now_gb)) };
    let Some(running) = Running::begin("resize") else { return already_running() };
    let live = Live::here();
    let work = move || {
        let containers = running_containers();
        let done = live.make_way().and_then(|()| resize_with(&live, gb, before));
        let left = start_again(&containers);
        running.end(match done {
            Ok(_) => match live.runtime.block_on(save_choice(&api, gb)) {
                Ok(()) => Ok(joined(format!("The disk can hold {gb} GB now."), left)),
                Err(error) => Err(joined(format!("The disk can hold {gb} GB now, but the choice was not saved: {error}"), left)),
            },
            Err(why) => Err(joined(why, left)),
        });
    };
    start_thread(work)
}

// ---------------------------------------------------------------- giving space back

/// Less than this is not worth stopping anything for.
const LEAST_SLACK: u64 = GIB;

/// Why no space can be given back; nothing was stopped yet. `free`: this PC's disk that holds
/// the machine's, needed only where a fresh disk is written.
fn shrink_refusal(seen: &Reading, free: Option<u64>) -> Option<Value> {
    let (Some(slack), Some(used)) = (seen.slack(), seen.used) else {
        return Some(refusal("unknown_size", "Ducky hasn't seen yet how much of the disk is used.".into(), Some("Start the Linux VM once, then try again.")));
    };
    if slack < LEAST_SLACK {
        return Some(refusal("nothing_to_give", format!("Only {} could come back.", gb_text(slack)), None));
    }
    // The files once as an archive and once on the fresh disk, while the old disk stays.
    let needs = used.saturating_mul(2).saturating_add(GIB);
    let free = free?;
    (free < needs).then(|| refusal("no_room", format!("This needs {} free on this PC for a while; {} are free.", gb_text(needs), gb_text(free)), Some("Free some space on that drive, then try again.")))
}

/// A WSL disk file never gets smaller, so its files go to a fresh one that takes the old one's
/// place: archive, fresh disk, swap. `wsl --export --vhd` is no help: it hands over the disk
/// file as it is. The old disk stays in `work` until the machine ran from the fresh one with
/// everything there.
struct WslDisk<'a> {
    distro: String,
    /// The distro's folder, with its `ext4.vhdx`.
    base: PathBuf,
    /// Beside `base`, so moving a disk between them is a rename.
    work: PathBuf,
    wsl: &'a dyn Fn(&[&str]) -> Result<String, String>,
    registered: &'a dyn Fn(&str) -> Option<PathBuf>,
}

/// A path as `wsl.exe` takes it: without the registry's `\\?\`.
fn for_wsl(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    text.strip_prefix(r"\\?\").map(String::from).unwrap_or(text)
}

/// Length and last write of a disk: the same again means nobody ran the machine in between.
/// Refused while WSL still holds it: Linux may still write to it, and it can't be moved.
fn stamp(path: &Path) -> Result<(u64, SystemTime), String> {
    if !wait_until_free(path) {
        return Err(format!("{} is being used by another process (os error 32)", path.display()));
    }
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((meta.len(), meta.modified().map_err(|e| e.to_string())?))
}

/// The step the tab shows while WSL still holds a disk.
pub const HELD_STEP: &str = "Waiting for WSL to let go of the disk";
/// WSL lets go of a stopped distro's disk when its own VM ends, a minute after the last distro.
#[cfg(windows)]
const LET_GO: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 90 });

/// Waits until nobody has `path` open; false when somebody still has. WSL 3 keeps every disk
/// it used for as long as any other distro runs.
fn wait_until_free(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let free = || !path.is_file() || std::fs::OpenOptions::new().read(true).write(true).share_mode(0).open(path).is_ok();
        if free() {
            return true;
        }
        let before = job().map(|job| job.step);
        step(HELD_STEP);
        let until = Instant::now() + LET_GO;
        let mut done = false;
        while !done && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(500));
            done = free();
        }
        if let Some(before) = before {
            step(&before);
        }
        done
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        true
    }
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    wait_until_free(from);
    std::fs::rename(from, to).map_err(|e| format!("{} could not be moved: {e}", from.display()))
}

impl WslDisk<'_> {
    fn disk(&self) -> PathBuf {
        self.base.join("ext4.vhdx")
    }
    fn fresh(&self) -> PathBuf {
        self.work.join("fresh.vhdx")
    }
    fn old(&self) -> PathBuf {
        self.work.join("old.vhdx")
    }
    /// The distro that exists only while the fresh disk is written and tried.
    fn trial(&self) -> String {
        format!("{}-fresh", self.distro)
    }

    /// Unregisters `name`; true once Windows no longer knows it, whatever WSL printed.
    fn unregister(&self, name: &str) -> Result<(), String> {
        let said = (self.wsl)(&["--unregister", name]);
        match (self.registered)(name) {
            None => Ok(()),
            Some(_) => Err(said.err().unwrap_or_else(|| format!("{name} is still registered"))),
        }
    }

    /// Writes the fresh disk and runs a program from it. The old one is only read. Answers the
    /// old disk's stamp.
    fn write(&self) -> Result<(u64, SystemTime), String> {
        let (archive, folder) = (self.work.join("disk.tar"), self.work.join("trial"));
        std::fs::create_dir_all(&self.work).map_err(|e| e.to_string())?;
        step("Copying the files off the disk");
        (self.wsl)(&["--export", &self.distro, &for_wsl(&archive)])?;
        let before = stamp(&self.disk())?;
        step("Writing a fresh disk");
        let trial = self.trial();
        (self.wsl)(&["--import", &trial, &for_wsl(&folder), &for_wsl(&archive), "--version", "2"])?;
        std::fs::remove_file(&archive).map_err(|e| e.to_string())?;
        (self.wsl)(&["--distribution", &trial, "--user", "root", "--exec", "true"])?;
        (self.wsl)(&["--terminate", &trial])?;
        // Out of its folder first: unregistering deletes the disk it finds there.
        rename(&folder.join("ext4.vhdx"), &self.fresh())?;
        self.unregister(&trial)?;
        Ok(before)
    }

    /// The fresh disk takes the old one's place, under the same name.
    fn swap(&self, before: (u64, SystemTime)) -> Result<(), String> {
        if stamp(&self.disk())? != before {
            return Err("The Linux VM was used while its files were copied. Try again when no agent uses it.".into());
        }
        // A rename replaces what is there: an old disk kept by an earlier try is never lost to it.
        if self.old().exists() {
            return Err(format!("An earlier disk is still kept at {}.", for_wsl(&self.old())));
        }
        rename(&self.disk(), &self.old())?;
        self.unregister(&self.distro)?;
        std::fs::create_dir_all(&self.base).map_err(|e| e.to_string())?;
        rename(&self.fresh(), &self.disk())?;
        (self.wsl)(&["--import-in-place", &self.distro, &for_wsl(&self.disk())]).map(drop)
    }

    /// The old disk back in its place. Nothing to do when it never left.
    fn put_back(&self) -> Result<(), String> {
        let register = || {
            (self.wsl)(&["--import-in-place", &self.distro, &for_wsl(&self.disk())])
                .map(drop)
                .map_err(|why| format!("{why}. The disk with all files is kept: {}", for_wsl(&self.disk())))
        };
        if !self.old().is_file() {
            // An earlier try brought the file back and Windows did not take it.
            return if self.disk().is_file() && (self.registered)(&self.distro).is_none() { register() } else { Ok(()) };
        }
        let safe = |why: String| format!("{why}. The disk with all files is kept: {}", for_wsl(&self.old()));
        // The old disk is outside the distro's folder: this can only delete the fresh one.
        if (self.registered)(&self.distro).is_some() && self.unregister(&self.distro).is_err() {
            // Still registered at the same folder: its disk back there is all it needs.
            if self.disk().is_file() {
                std::fs::remove_file(self.disk()).map_err(|e| safe(e.to_string()))?;
            }
            return rename(&self.old(), &self.disk()).map_err(safe);
        }
        std::fs::create_dir_all(&self.base).map_err(|e| safe(e.to_string()))?;
        if self.disk().is_file() {
            std::fs::remove_file(self.disk()).map_err(|e| safe(e.to_string()))?;
        }
        rename(&self.old(), &self.disk()).map_err(safe)?;
        register()
    }

    /// Removes what the work left. Never with the old disk still in it unless `with_old`.
    fn clean(&self, with_old: bool) {
        if (self.registered)(&self.trial()).is_some() {
            let _ = self.unregister(&self.trial());
        }
        if with_old || !self.old().is_file() {
            wait_until_free(&self.old());
            let _ = std::fs::remove_dir_all(&self.work);
        }
    }
}

/// How far a shrink came, on disk before each step that needs it after a crash.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    /// The old disk is in its place.
    Copying,
    /// Between the two disks: the old one goes back.
    Swapping,
    /// The fresh disk is in its place and may have been used since.
    Swapped,
}

fn note_stage(journal: &Path, disk: &WslDisk, stage: Stage) -> Result<(), String> {
    let name = match stage {
        Stage::Copying => "copying",
        Stage::Swapping => "swapping",
        Stage::Swapped => "swapped",
    };
    let text = json!({"stage": name, "distro": disk.distro, "base": disk.base, "work": disk.work}).to_string();
    let half = journal.with_extension("tmp");
    std::fs::write(&half, text).and_then(|()| std::fs::rename(&half, journal)).map_err(|e| format!("The step could not be written down: {e}"))
}

fn noted(journal: &Path) -> Option<(Stage, String, PathBuf, PathBuf)> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(journal).ok()?).ok()?;
    let stage = match v["stage"].as_str()? {
        "copying" => Stage::Copying,
        "swapping" => Stage::Swapping,
        "swapped" => Stage::Swapped,
        _ => return None,
    };
    Some((stage, v["distro"].as_str()?.to_string(), v["base"].as_str()?.into(), v["work"].as_str()?.into()))
}

fn forget_journal(journal: &Path) {
    let _ = std::fs::remove_file(journal);
}

/// Moves the machine to a fresh disk. On any failure the old disk is in its place again and
/// the machine runs from it.
fn renew(machine: &dyn Machine, disk: &WslDisk, journal: &Path) -> Result<(), String> {
    let held = machine.contents()?;
    step("Stopping the Linux VM");
    if let Err(why) = machine.stop() {
        return Err(with_start(why, machine.start()));
    }
    let undo = |why: String, stop: bool| {
        step("Going back to the old disk");
        if stop {
            let _ = machine.stop();
        }
        if let Err(worse) = disk.put_back() {
            // The journal stays: the next start of the machine tries this again.
            return format!("{why} The old disk could not be put back yet: {worse}");
        }
        disk.clean(false);
        forget_journal(journal);
        with_start(why, machine.start())
    };
    disk.clean(false);
    let old_bytes = std::fs::metadata(disk.disk()).map_or(0, |m| m.len());
    let written = note_stage(journal, disk, Stage::Copying).and_then(|()| disk.write());
    let before = match written {
        Ok(before) => before,
        Err(why) => return Err(undo(why, false)),
    };
    if std::fs::metadata(disk.fresh()).map_or(u64::MAX, |m| m.len()) >= old_bytes {
        return Err(undo("A fresh disk would not be smaller, so the old one stays.".into(), false));
    }
    step("Putting the fresh disk in place");
    if let Err(why) = note_stage(journal, disk, Stage::Swapping).and_then(|()| disk.swap(before)) {
        return Err(undo(why, false));
    }
    if let Err(why) = note_stage(journal, disk, Stage::Swapped) {
        return Err(undo(why, false));
    }
    step("Starting the Linux VM from the fresh disk");
    if let Err(why) = machine.start() {
        return Err(undo(format!("The Linux VM didn't start from the fresh disk: {why}"), true));
    }
    match machine.contents() {
        Ok(now) if held.iter().all(|one| now.contains(one)) => {}
        Ok(now) => {
            let gone = held.iter().filter(|one| !now.contains(one)).count();
            return Err(undo(format!("{gone} volumes or images were missing on the fresh disk."), true));
        }
        Err(why) => return Err(undo(format!("The fresh disk could not be checked: {why}"), true)),
    }
    disk.clean(true);
    forget_journal(journal);
    Ok(())
}

/// Puts right what a shrink left when Ducky ended in the middle of it.
/// ponytail: after a crash between the swap and its check, the fresh disk stays (it may have
/// been used since) and the old one goes once the machine runs; it isn't compared again.
/// An error: the old disk is not in its place, so the machine must not start.
fn recover_with(journal: &Path, machine_runs: impl FnOnce() -> bool, wsl: &dyn Fn(&[&str]) -> Result<String, String>, registered: &dyn Fn(&str) -> Option<PathBuf>) -> Result<(), String> {
    let Some((stage, distro, base, work)) = noted(journal) else { return Ok(()) };
    let disk = WslDisk { distro, base, work, wsl, registered };
    match stage {
        Stage::Copying => disk.clean(false),
        Stage::Swapping => {
            if let Err(why) = disk.put_back() {
                tracing::warn!(target: "sandbox_vm", %why, "the VM's old disk is not back in its place yet");
                return Err(format!("The Linux VM's disk could not be put back in its place, so the VM stays off: {why}"));
            }
            disk.clean(false);
        }
        Stage::Swapped if machine_runs() => disk.clean(true),
        Stage::Swapped => return Ok(()),
    }
    forget_journal(journal);
    Ok(())
}

fn journal_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-vm-disk-shrink.json")
}

/// Held for as long as a shrink works, so no other Ducky process "recovers" it meanwhile.
fn hold_lock() -> Option<std::fs::File> {
    let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(crate::app_data_dir().join("sandbox-vm-disk.lock")).ok()?;
    file.try_lock().ok().map(|()| file)
}

/// [`recover_with`] for this Ducky. One stat when there is nothing to do.
fn recover() -> Result<(), String> {
    let journal = journal_path();
    if !journal.is_file() {
        return Ok(());
    }
    // Held: a shrink works right now, maybe this very process starting the fresh disk.
    let Some(_alone) = hold_lock() else { return Ok(()) };
    let runs = || super::vm::production().is_some_and(|engine| engine.state() == EngineState::Ready);
    recover_with(&journal, runs, &wsl_command, &distro_base)
}

fn wsl_command(args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new(super::wsl::wsl_exe());
    cmd.args(args).env("WSL_UTF8", "1");
    let said = run(cmd, DISK_LIMIT);
    if let [verb, name, ..] = args {
        if verb.starts_with("--import") {
            super::vm::start_menu::hide(name);
        }
    }
    said
}

/// The whole shrink on its own thread: what the tab shows at the end.
fn give_back(live: &Live) -> Result<String, String> {
    step("Starting the Linux VM");
    live.start()?;
    let before = live.look();
    let lima = live.driver.os.lima();
    let own = distro(&live.driver.machine);
    let base = if lima { None } else { Some(distro_base(&own).ok_or("Windows doesn't say where the Linux VM's disk is.")?) };
    // Asked again with fresh figures: the first answer may have been the last look's.
    if let Some(no) = shrink_refusal(&before, base.as_deref().map(super::image_archive::disk_free)) {
        return Err(no["error"].as_str().unwrap_or_default().to_string());
    }
    step("Marking the unused space");
    let trimmed = live.trim();
    let mut left = None;
    match base {
        // The disk file lets go of trimmed blocks itself: nothing stops.
        None => trimmed?,
        Some(base) => {
            live.make_way()?;
            let work = base.parent().ok_or("The Linux VM's disk has no folder of its own.")?.join(format!("{own}-shrink"));
            let containers = running_containers();
            let disk = WslDisk { distro: own, base, work, wsl: &wsl_command, registered: &distro_base };
            let renewed = renew(live, &disk, &journal_path());
            left = start_again(&containers);
            renewed.map_err(|why| joined(in_use(why, &live.other_distros()), left.clone()))?;
        }
    }
    let after = live.look();
    let (Some(was), Some(is)) = (before.file, after.file) else {
        return Ok(joined("Done; the disk file's new size could not be read.".into(), left));
    };
    if is >= was {
        return Err(joined(format!("The disk file is still {}.", gb_text(is)), left));
    }
    Ok(joined(format!("{} came back: the disk file went from {} to {}.", gb_text(was - is), gb_text(was), gb_text(is)), left))
}

/// `sandbox_vm_disk("shrink")`: refused at once, or started: `{ok, started}`.
async fn shrink() -> Value {
    let looked = tokio::task::spawn_blocking(|| {
        if let Err(why) = recover() {
            return Some(refusal("unknown", why, Some("Restart the PC, then try again.")));
        }
        let base = if Os::current().lima() { None } else { distro_base(&distro(&PodmanDriver::for_this_ducky().machine)) };
        shrink_refusal(&read_now().0, base.as_deref().map(super::image_archive::disk_free))
    });
    match looked.await {
        Ok(None) => {}
        Ok(Some(no)) => return no,
        Err(error) => return refusal("unknown", error.to_string(), None),
    }
    let Some(running) = Running::begin("shrink") else { return already_running() };
    let live = Live::here();
    start_thread(move || {
        let done = match hold_lock() {
            Some(_alone) => give_back(&live),
            None => Err("Another Ducky window is changing the disk.".into()),
        };
        running.end(done);
    })
}

/// Runs a change on its own thread. One that can't start drops its [`Running`]: the job ends.
fn start_thread(work: impl FnOnce() + Send + 'static) -> Value {
    match std::thread::Builder::new().name("sandbox-vm-disk".into()).spawn(work) {
        Ok(_) => json!({"ok": true, "started": true}),
        Err(error) => refusal("unknown", format!("no thread for the change: {error}"), Some("Try again.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    fn seen(size: u64, used: u64, file: u64) -> Reading {
        Reading { size: Some(size * GB), used: Some(used * GB), file: Some(file * GB), at: 1000.0 }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-vm-disk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn slack_is_file_minus_used() {
        assert_eq!(seen(60, 12, 34).slack(), Some(22 * GB));
        assert_eq!(seen(60, 12, 10).slack(), Some(0), "a file smaller than its files has nothing to give");
        let shown = seen(60, 12, 34).shown(true);
        assert_eq!((&shown["size_mb"], &shown["used_mb"], &shown["file_mb"], &shown["slack_mb"]), (&json!(61440), &json!(12288), &json!(34816), &json!(22528)));
    }

    #[test]
    fn an_unknown_size_stays_unknown() {
        assert_eq!(Reading { file: None, ..seen(60, 12, 34) }.slack(), None);
        assert_eq!(Reading { used: None, ..seen(60, 12, 34) }.slack(), None);
        let shown = Reading::default().shown(false);
        for key in ["size_mb", "used_mb", "file_mb", "slack_mb", "measured_at"] {
            assert!(shown[key].is_null(), "{key} is unknown, not 0");
        }
        for said in ["", "Filesystem 1-blocks Used Available Capacity Mounted on", "df: /: Permission denied", "Filesystem x\n/dev/sdc - - - - /"] {
            assert_eq!(parse_df(said), None, "{said:?}");
        }
    }

    #[test]
    fn df_is_read_after_whatever_the_login_prints() {
        let said = "Welcome\nFilesystem     1-blocks        Used    Available Capacity Mounted on\n/dev/sdd   1081101176832 12884901888 1013218242560       2% /\n";
        assert_eq!(parse_df(said), Some((1_081_101_176_832, 12_884_901_888)));
    }

    #[test]
    fn a_sleeping_machine_answers_the_last_look_and_is_not_asked() {
        let kept = tmp("sleep").join("kept.json");
        let asked = std::cell::Cell::new(0);
        let look = || {
            asked.set(asked.get() + 1);
            seen(60, 12, 34)
        };
        assert_eq!(reading(Some(EngineState::Sleeping), look, &kept), (Reading::default(), false), "never looked: all unknown");
        keep(&kept, &seen(60, 11, 30));
        assert_eq!(reading(Some(EngineState::Sleeping), look, &kept), (seen(60, 11, 30), false));
        assert_eq!(asked.get(), 0, "a sleeping machine is not asked");
        assert_eq!(reading(Some(EngineState::Ready), look, &kept), (seen(60, 12, 34), true));
        // A look that failed inside the machine never replaces the good one.
        keep(&kept, &Reading { at: 2000.0, ..Reading::default() });
        assert_eq!(reading(Some(EngineState::Ready), Reading::default, &kept), (seen(60, 11, 30), false));
    }

    /// A machine that writes down what is asked of it and fails where told.
    #[derive(Default)]
    struct Fake {
        did: std::cell::RefCell<Vec<String>>,
        /// Steps that fail, each once.
        fails: std::cell::RefCell<Vec<&'static str>>,
        after: Reading,
        /// What `contents` answers, one after another; the last one stays.
        holds: std::cell::RefCell<Vec<Vec<String>>>,
    }

    impl Fake {
        fn failing(steps: &[&'static str]) -> Fake {
            Fake { fails: std::cell::RefCell::new(steps.to_vec()), after: seen(60, 12, 34), ..Fake::default() }
        }

        fn does(&self, what: &str) -> Result<(), String> {
            self.did.borrow_mut().push(what.to_string());
            let mut fails = self.fails.borrow_mut();
            match fails.iter().position(|f| *f == what) {
                Some(at) => Err(format!("{} failed", fails.remove(at))),
                None => Ok(()),
            }
        }
    }

    impl Machine for Fake {
        fn stop(&self) -> Result<(), String> {
            self.does("stop")
        }
        fn start(&self) -> Result<(), String> {
            self.does("start")
        }
        fn look(&self) -> Reading {
            self.after
        }
        fn set_size(&self, gb: u32) -> Result<(), String> {
            self.does(&format!("size {gb}"))
        }
        fn contents(&self) -> Result<Vec<String>, String> {
            let mut holds = self.holds.borrow_mut();
            Ok(if holds.len() > 1 { holds.remove(0) } else { holds.first().cloned().unwrap_or_default() })
        }
        fn trim(&self) -> Result<(), String> {
            self.does("trim")
        }
    }

    /// WSL as far as a shrink uses it, on real files: `fails` is a verb that answers an error.
    struct FakeWsl {
        registered: std::cell::RefCell<std::collections::BTreeMap<String, PathBuf>>,
        fails: std::cell::RefCell<Vec<&'static str>>,
        said: std::cell::RefCell<Vec<String>>,
        /// What a failing verb prints.
        prints: std::cell::Cell<&'static str>,
    }

    const OLD: &str = "the old disk, with a lot of unused space";
    const FRESH: &str = "the files";

    impl FakeWsl {
        fn at(root: &Path, fails: &[&'static str]) -> FakeWsl {
            let base = root.join("podman-m");
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join("ext4.vhdx"), OLD).unwrap();
            FakeWsl { registered: std::cell::RefCell::new([("podman-m".to_string(), base)].into()), fails: std::cell::RefCell::new(fails.to_vec()), said: Default::default(), prints: Default::default() }
        }

        fn run(&self, args: &[&str]) -> Result<String, String> {
            self.said.borrow_mut().push(args.join(" "));
            let line = args.join(" ");
            let failing = self.fails.borrow().iter().position(|verb| *verb == args[0] || *verb == line);
            if let Some(at) = failing {
                self.fails.borrow_mut().remove(at);
                return Err(failure(&format!("wsl {}", args[0]), Some(1), self.prints.get()));
            }
            match args[0] {
                "--export" => std::fs::write(args[2], FRESH).unwrap(),
                "--import" => {
                    std::fs::create_dir_all(args[2]).unwrap();
                    std::fs::copy(args[3], Path::new(args[2]).join("ext4.vhdx")).unwrap();
                    self.registered.borrow_mut().insert(args[1].into(), args[2].into());
                }
                // As WSL: the disk in the distro's folder goes with it.
                "--unregister" => {
                    let base = self.registered.borrow_mut().remove(args[1]).ok_or("no such distro")?;
                    let _ = std::fs::remove_file(base.join("ext4.vhdx"));
                }
                "--import-in-place" => {
                    assert!(Path::new(args[2]).is_file(), "registered without a disk");
                    self.registered.borrow_mut().insert(args[1].into(), Path::new(args[2]).parent().unwrap().into());
                }
                _ => {}
            }
            Ok(String::new())
        }

        /// The machine's disk, when Windows knows the machine and the file is there.
        fn disk(&self) -> Option<String> {
            std::fs::read_to_string(self.registered.borrow().get("podman-m")?.join("ext4.vhdx")).ok()
        }
    }

    /// One shrink over `wsl`; answers how it went.
    fn renewed(root: &Path, pc: &Fake, wsl: &FakeWsl) -> Result<(), String> {
        let (run, known) = (|args: &[&str]| wsl.run(args), |name: &str| wsl.registered.borrow().get(name).cloned());
        let disk = WslDisk { distro: "podman-m".into(), base: root.join("podman-m"), work: root.join("podman-m-shrink"), wsl: &run, registered: &known };
        renew(pc, &disk, &root.join("journal.json"))
    }

    #[test]
    fn a_shrink_without_room_is_refused() {
        let code = |seen: &Reading, free| shrink_refusal(seen, free).map(|no| no["code"].as_str().unwrap().to_string());
        let disk = seen(1000, 12, 34);
        assert_eq!(code(&disk, Some(24 * GB)).as_deref(), Some("no_room"), "the used part twice, and a little");
        assert_eq!(code(&disk, Some(25 * GB)), None);
        assert_eq!(code(&disk, None), None, "Linux writes no second disk");
        assert_eq!(code(&Reading { file: Some(12 * GB + GB / 2), ..disk }, Some(500 * GB)).as_deref(), Some("nothing_to_give"));
        assert_eq!(code(&Reading::default(), Some(500 * GB)).as_deref(), Some("unknown_size"));
    }

    #[test]
    fn a_shrink_swaps_the_disk_under_the_same_name() {
        let root = tmp("swap");
        let (pc, wsl) = (Fake::failing(&[]), FakeWsl::at(&root, &[]));
        renewed(&root, &pc, &wsl).unwrap();
        assert_eq!(wsl.disk().as_deref(), Some(FRESH));
        assert_eq!(wsl.registered.borrow().len(), 1, "the trial distro is gone");
        assert!(!root.join("podman-m-shrink").exists() && !root.join("journal.json").exists(), "nothing is left behind");
        assert_eq!(*pc.did.borrow(), ["stop", "start"]);
        assert!(!wsl.said.borrow().iter().any(|line| line.contains("--shutdown") || line.contains("--vhd")));
    }

    #[test]
    fn a_failed_shrink_keeps_the_disk() {
        for verb in ["--export", "--import", "--distribution", "--terminate", "--unregister", "--import-in-place"] {
            let root = tmp(&format!("fail{verb}"));
            let (pc, wsl) = (Fake::failing(&[]), FakeWsl::at(&root, &[verb]));
            assert!(renewed(&root, &pc, &wsl).is_err(), "{verb}");
            assert_eq!(wsl.disk().as_deref(), Some(OLD), "{verb}: the old disk is in its place");
            assert_eq!(pc.did.borrow().last().map(String::as_str), Some("start"), "{verb}: the machine runs again");
            assert!(!root.join("podman-m-shrink").exists() && !root.join("journal.json").exists(), "{verb}: nothing is left behind");
        }
        // Windows won't let go of the machine in the middle of the swap, once or for good.
        for times in [1, 2] {
            let root = tmp(&format!("held{times}"));
            let (pc, wsl) = (Fake::failing(&[]), FakeWsl::at(&root, &vec!["--unregister podman-m"; times]));
            assert!(renewed(&root, &pc, &wsl).is_err());
            assert_eq!(wsl.disk().as_deref(), Some(OLD), "refused {times} times");
        }
        // The fresh disk is in place, but the machine doesn't start from it.
        let root = tmp("nostart");
        let (pc, wsl) = (Fake::failing(&["start"]), FakeWsl::at(&root, &[]));
        assert!(renewed(&root, &pc, &wsl).unwrap_err().contains("didn't start from the fresh disk"));
        assert_eq!(wsl.disk().as_deref(), Some(OLD));
    }

    #[test]
    fn a_failed_shrink_says_why_and_not_wsls_warning_about_a_path() {
        for (prints, why) in [
            ("wsl: Failed to translate 'C:\\Program Files\\X'\r\nThe disk is still in use by another Linux system.\r\n", "The disk is still in use by another Linux system (exit code 1)"),
            ("wsl: Failed to translate 'C:\\Program Files\\X'\r\n", "wsl --export ended with exit code 1"),
            ("", "wsl --export ended with exit code 1"),
        ] {
            let root = tmp("why");
            let (pc, wsl) = (Fake::failing(&[]), FakeWsl::at(&root, &["--export"]));
            wsl.prints.set(prints);
            let said = renewed(&root, &pc, &wsl).unwrap_err();
            assert!(said.starts_with(why) && !said.contains("Program Files"), "{said}");
        }
        // Still read as "somebody has the disk open", so the way out is told.
        assert!(held(&failure("wsl --manage", Some(-1), "The process cannot access the file because it is being used by another process.")));
    }

    #[test]
    fn a_volume_missing_on_the_fresh_disk_brings_the_old_one_back() {
        let root = tmp("missing");
        let (pc, wsl) = (Fake::failing(&[]), FakeWsl::at(&root, &[]));
        *pc.holds.borrow_mut() = vec![vec!["volume db".into(), "image a".into()], vec!["image a".into()]];
        assert!(renewed(&root, &pc, &wsl).unwrap_err().starts_with("1 volumes or images were missing"));
        assert_eq!(wsl.disk().as_deref(), Some(OLD));
    }

    #[test]
    fn a_crash_at_each_stage_is_put_right() {
        // Between the disks: the old one lies in the work folder and Windows knows no machine.
        let root = tmp("crash");
        let wsl = FakeWsl::at(&root, &[]);
        let (run, known) = (|args: &[&str]| wsl.run(args), |name: &str| wsl.registered.borrow().get(name).cloned());
        let disk = WslDisk { distro: "podman-m".into(), base: root.join("podman-m"), work: root.join("work"), wsl: &run, registered: &known };
        let journal = root.join("journal.json");
        std::fs::create_dir_all(&disk.work).unwrap();
        rename(&disk.disk(), &disk.old()).unwrap();
        disk.unregister("podman-m").unwrap();
        note_stage(&journal, &disk, Stage::Swapping).unwrap();
        // Windows doesn't take the disk back: the start is refused, and the next one tries again.
        let broken = |_: &[&str]| -> Result<String, String> { Err("wsl failed".into()) };
        let why = recover_with(&journal, || false, &broken, &known).unwrap_err();
        assert!(why.contains("stays off") && why.contains("is kept") && journal.exists(), "{why}");
        assert!(known("podman-m").is_none() && !disk.old().exists(), "the file is back, but Windows knows no machine");
        recover_with(&journal, || false, &run, &known).unwrap();
        assert!(known("podman-m").is_some(), "never a start that would make a new, empty one");
        assert_eq!(wsl.disk().as_deref(), Some(OLD));
        assert!(!journal.exists() && !disk.work.exists());

        // After the swap the fresh disk may hold new work: it stays, the old one goes only once it runs.
        std::fs::create_dir_all(&disk.work).unwrap();
        std::fs::write(disk.old(), OLD).unwrap();
        std::fs::write(disk.disk(), "new work").unwrap();
        note_stage(&journal, &disk, Stage::Swapped).unwrap();
        recover_with(&journal, || false, &run, &known).unwrap();
        assert!(disk.old().is_file() && journal.exists(), "not running yet: nothing is deleted");
        recover_with(&journal, || true, &run, &known).unwrap();
        assert_eq!(wsl.disk().as_deref(), Some("new work"));
        assert!(!journal.exists() && !disk.work.exists());
    }

    #[test]
    fn below_use_is_refused() {
        let code = |os, gb, seen: &Reading| size_refusal(os, gb, seen, 20, Some((2, 5, 0))).map(|no| no["code"].as_str().unwrap().to_string());
        let disk = seen(1000, 12, 34);
        assert_eq!(code(Os::Windows, 12, &disk).as_deref(), Some("too_small"), "exactly the used part leaves no room");
        assert_eq!(code(Os::Windows, 13, &disk), None);
        assert_eq!(code(Os::Windows, 60, &disk), None);
        assert_eq!(code(Os::Windows, 9, &disk).as_deref(), Some("invalid"));
        assert_eq!(code(Os::Windows, 60, &Reading::default()).as_deref(), Some("unknown_size"), "a guess could cut off files");
        // Lima refuses to start a machine whose disk should shrink: never asked of it.
        assert_eq!(code(Os::Linux, 19, &seen(18, 12, 14)).as_deref(), Some("only_grows"));
        assert_eq!(code(Os::Linux, 60, &seen(18, 12, 14)), None);
    }

    #[test]
    fn an_old_wsl_offers_the_update() {
        for old in [None, Some((2, 4, 13))] {
            let no = size_refusal(Os::Windows, 60, &seen(1000, 12, 34), 20, old).unwrap();
            assert_eq!(no["code"], "wsl_old");
            assert!(no["fix"].as_str().unwrap().contains("Update WSL"));
        }
        assert!(size_refusal(Os::Linux, 60, &seen(18, 12, 14), 20, None).is_none(), "no WSL on Linux");
    }

    #[test]
    fn a_resize_stops_changes_and_starts() {
        let pc = Fake::failing(&[]);
        assert_eq!(resize_with(&pc, 60, 20), Ok(seen(60, 12, 34)));
        assert_eq!(*pc.did.borrow(), ["stop", "size 60", "start"]);
        // Asked for 100, still 60: said, not hidden.
        assert!(resize_with(&Fake::failing(&[]), 100, 20).unwrap_err().contains("still sees 60.0 GB"));
    }

    #[test]
    fn a_failed_resize_leaves_a_running_machine() {
        let pc = Fake::failing(&["size 60"]);
        assert_eq!(resize_with(&pc, 60, 20), Err("size 60 failed".into()));
        assert_eq!(*pc.did.borrow(), ["stop", "size 60", "start"]);
        let pc = Fake::failing(&["start"]);
        assert!(resize_with(&pc, 60, 20).unwrap_err().starts_with("The Linux VM didn't start with 60 GB"));
        assert_eq!(*pc.did.borrow(), ["stop", "size 60", "start", "stop", "size 20", "start"], "the size before comes back");
    }

    #[test]
    fn only_duckys_machine_is_named_and_wsl_is_never_shut_down() {
        assert_eq!(wsl_size_args("uefn-ducky-1a", 60), ["--manage", "podman-uefn-ducky-1a", "--resize", "60GB"]);
        assert_eq!(lima_size_args("ducky-1", 60), ["edit", "--tty=false", "--disk=60", "ducky-1"]);
        // A Mac's disk is Lima's as well.
        let seen = Reading { size: Some(20 * GIB), used: Some(4 * GIB), file: Some(6 * GIB), at: 1.0 };
        assert_eq!((smallest_gb(Os::MacOs, &seen, 20), smallest_gb(Os::MacOs, &seen, 20)), (Some(20), smallest_gb(Os::Linux, &seen, 20)));
        assert!(size_refusal(Os::MacOs, 40, &seen, 20, None).is_none(), "it grows, and no WSL is asked for");
        assert_eq!(size_refusal(Os::MacOs, 12, &seen, 20, None).unwrap()["code"], "only_grows");
        assert!(no_trim("fstrim: /: the discard operation is not supported (exit code 1)".into()).contains("can't hand unused space back"));
        assert_eq!(no_trim("the machine is off".into()), "the machine is off");
        let source = include_str!("vm_disk.rs");
        let code = &source[..source.find("#[cfg(test)]").unwrap()];
        assert!(!code.contains("[\"--shutdown\""), "never all of WSL");
        let others = ["Ubuntu".to_string()];
        assert!(in_use("Error code: Wsl/Service/WSL_E_DISTRO_NOT_STOPPED".into(), &others).contains("Ubuntu"));
        assert!(in_use("ext4.vhdx: Der Prozess kann nicht zugreifen (os error 32)".into(), &others).contains("Ubuntu"));
        assert_eq!(in_use("disk full".into(), &others), "disk full", "another fault is not blamed on them");
    }

    /// WSL 3.0.5 with another distro running: the stopped machine's disk could be archived, but
    /// was still held 90 seconds later. The shrink failed with Windows' bare "os error 32".
    #[cfg(windows)]
    #[test]
    fn a_disk_wsl_holds_is_not_moved_and_the_other_distros_are_named() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tmp("held-disk");
        let (pc, wsl) = (Fake::failing(&[]), FakeWsl::at(&root, &[]));
        let disk = root.join("podman-m").join("ext4.vhdx");
        let holds = std::fs::OpenOptions::new().read(true).share_mode(1).open(&disk).unwrap();
        let why = in_use(renewed(&root, &pc, &wsl).unwrap_err(), &["Ubuntu".to_string()]);
        assert!(why.contains("your other Linux distros run: Ubuntu"), "{why}");
        assert!(!wsl.said.borrow().iter().any(|line| line.starts_with("--import")), "no second disk is written for nothing");
        assert_eq!(*pc.did.borrow(), ["stop", "start"], "the machine runs again");
        drop(holds);
        assert_eq!(wsl.disk().as_deref(), Some(OLD));
        assert!(!root.join("podman-m-shrink").exists() && !root.join("journal.json").exists());
        renewed(&root, &pc, &wsl).unwrap();
        assert_eq!(wsl.disk().as_deref(), Some(FRESH), "let go: the next try works");
    }

    #[test]
    fn no_choice_is_duckys_own_size() {
        assert_eq!(chosen_or_own(0), crate::sandbox::vm::windows::DISK_GB);
        assert_eq!(chosen_or_own(60), 60);
        assert_eq!(chosen_or_own(5000), MAX_GB);
    }

    #[test]
    fn a_change_that_dies_ends_its_job() {
        let running = Running::begin("resize").unwrap();
        assert!(Running::begin("shrink").is_none(), "one at a time");
        drop(running);
        let ended = job().unwrap();
        assert!(!ended.running && ended.error.is_some());
        assert!(!HELD_DOWN.load(Ordering::SeqCst), "the machine may start again");
    }

    #[test]
    fn the_script_is_quoted_only_where_ssh_joins_the_words() {
        assert_eq!(guest_args(Os::Linux, "ducky-1", true, "fstrim -v /"), ["shell", "--workdir", "/", "ducky-1", "sudo", "sh", "-c", "fstrim -v /"]);
        let windows = guest_args(Os::Windows, "uefn-ducky-1a", false, "df -B1 -P /");
        assert_eq!(windows[..5], ["machine", "ssh", "uefn-ducky-1a", "sh", "-c"]);
        assert_eq!(windows[5], crate::sandbox::wsl::quote("df -B1 -P /"));
    }
}
