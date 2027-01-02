//! What starts, stops and updates the machine: the trait, and Podman behind it.

use super::*;

// ---------------------------------------------------------------- driver

/// The side effects the engine needs. `PodmanDriver` runs the real commands; tests fake it.
pub trait Driver: Send + Sync {
    fn probe(&self) -> Probes;
    /// `progress` names the step it is on ('downloading Podman', 'making the machine'...).
    fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()>;
    fn start(&self) -> VmResult<()>;
    fn stop(&self) -> VmResult<()>;
    /// `podman ps --format json`: the running containers.
    fn containers(&self) -> VmResult<String>;
    /// False where there is no machine to stop or wake (test engines); every real OS has one.
    fn has_machine(&self) -> bool {
        true
    }
    /// Asked before a machine that is off is started or made: does the PC have room for it?
    fn room(&self) -> VmResult<()> {
        Ok(())
    }
    /// Ducky's Podman or Lima folder exists. A file check: never runs a program.
    fn set_up_before(&self) -> bool;
    /// A running machine shows this Ducky's sandboxes folder at `/ducky/data`. False sends it
    /// through [`Driver::start`] once, which mounts it: a machine another Ducky process started
    /// (its own data root) read Ready, and every run here failed `statfs /ducky/data/<sandbox>`.
    fn mounted_here(&self) -> bool {
        true
    }
    /// The machine is about to stop: keep which saved-data volumes it holds ([`super::super::at_stop`]),
    /// for a removal that finds it stopped. Can't list them: nothing is kept.
    fn note_volumes(&self) {}
    /// The machine runs or is about to: what [`Driver::note_volumes`] kept counts no more.
    fn forget_volumes(&self) {}
    /// This process uses the machine (it asked for it ready).
    fn note_user(&self) {}
    /// This process stopped the machine, so it uses it no more. A share kept past the stop held
    /// the machine up for good once another Ducky process started it.
    fn let_go(&self) {}
    /// Another Ducky process uses the machine too (the live tests' backends, a backend that is
    /// taking over from one that is quitting): the idle and shutdown stops leave it up, since
    /// a stop ends every box and stack in it.
    fn others_use(&self) -> bool {
        false
    }
    /// Another process is bringing the machine up (its bring-up runs, not just its look under
    /// the start lock): a Ready read is not ready for work yet, since its folder may not be
    /// mounted again.
    fn bringing_up_elsewhere(&self) -> bool {
        false
    }
    /// The pinned engine client and the machine as `upgrade::switch` drives it; None where
    /// there is no client outside the machine (Linux, macOS) or the pin is not unpacked yet.
    fn upgrade_target(&self) -> Option<Upgrade<'_>> {
        None
    }
    /// The machine moved to `record.current`: use that client from now on.
    fn switched(&self, _record: &upgrade::Record) {}
}

/// What [`Driver::upgrade_target`] hands `upgrade::switch`.
pub struct Upgrade<'a> {
    pub pinned: upgrade::Client,
    /// `upgrade::record_path(app data)`.
    pub record: PathBuf,
    pub machine: Box<dyn upgrade::Machine + 'a>,
}

/// Whether each of these `ducky-vol-*` volumes has a verified recovery copy.
pub type RecoveryCheck = fn(&[String]) -> bool;
pub(super) static RECOVERY_CHECK: OnceLock<RecoveryCheck> = OnceLock::new();

/// Connects the check that saved sandbox data has a verified recovery copy (`backup::recovery_copies`).
pub fn connect_recovery_check(check: RecoveryCheck) -> bool {
    RECOVERY_CHECK.set(check).is_ok()
}

/// May an engine update go? With no `ducky-vol-*` volume there is nothing to risk; else the
/// connected check decides. Volumes nobody could list, or no check, make the update wait.
pub fn recovery_ok(check: Option<RecoveryCheck>, ducky_volumes: impl FnOnce() -> Option<Vec<String>>) -> bool {
    match ducky_volumes() {
        None => false,
        Some(names) => names.is_empty() || check.is_some_and(|check| check(&names)),
    }
}

/// Running containers of any kind (boxes too) in a `podman ps --format json` answer.
pub fn running_containers(ps_json: &str) -> usize {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(ps_json.trim()) else {
        return 0;
    };
    list.iter().filter(|c| c["State"].as_str().is_none_or(|s| s.eq_ignore_ascii_case("running"))).count()
}

/// The `ducky-vol-*` volumes of a `podman volume ls --format json` answer; None when it can't be read.
pub fn ducky_volumes(ls_json: &str) -> Option<Vec<String>> {
    let list: Vec<Value> = match ls_json.trim() {
        "" => Vec::new(),
        text => serde_json::from_str(text).ok()?,
    };
    Some(list.iter().filter_map(|v| v["Name"].as_str()).filter(|n| n.starts_with("ducky-vol-")).map(String::from).collect())
}

/// Running containers in a `podman ps --format json` answer that are not idle boxes. A box
/// (`sleep infinity`, label `ducky.box` or a `ducky-box` name, as `rows::parse_ps`) waits
/// for work and never counts as use; a stack, cluster or image run does.
pub fn working_containers(ps_json: &str) -> usize {
    working(ps_json).len()
}

pub(super) fn working(ps_json: &str) -> Vec<Value> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(ps_json.trim()) else {
        return Vec::new();
    };
    list.into_iter()
        .filter(|c| c["State"].as_str().is_none_or(|s| s.eq_ignore_ascii_case("running")))
        .filter(|c| !is_box(c))
        .collect()
}

/// A chat's idle box (`guest::run_args`): named `ducky-<chat>`, made from the `ducky-box:<hash>`
/// image (its `ducky.image` label), newer ones labelled `ducky.box`. Only the first and last
/// were checked, so a real box counted as work and the VM never went idle (S9
/// `review_a_vm_left_running_stops`: the held row was `ducky-<chat>`, image `ducky-box:d664…`).
/// The box image carries `ducky.box` too, and every container made from it (or from an image
/// built on it) inherits the label: one started as a run, a stack or a saved container is work.
pub(super) fn is_box(c: &Value) -> bool {
    let label = |key: &str| c["Labels"][key].as_str().unwrap_or_default();
    if [RUN_LABEL, "com.docker.compose.project", "ducky.container"].iter().any(|key| !label(key).is_empty()) {
        return false;
    }
    !label("ducky.box").is_empty()
        || is_box_repo(label(super::super::guest::IMAGE_LABEL))
        || c["Names"].as_array().into_iter().flatten().any(|n| n.as_str().is_some_and(|n| n == super::super::image::REPO || n.starts_with("ducky-box-")))
}

/// `name` is an image of Ducky's own box repo, exactly: `ducky-box:<tag>`, as Podman lists it
/// too (`localhost/ducky-box:<tag>`). `me/my-ducky-box` and `ducky-boxer` are a person's.
pub fn is_box_repo(name: &str) -> bool {
    let bare = name.strip_prefix("localhost/").unwrap_or(name);
    bare.split([':', '@']).next() == Some(super::super::image::REPO)
}

/// When this run of Ducky first reached for the VM (unix seconds). A container started
/// before it was started by an earlier run, so no live owner in this run holds it.
pub fn born() -> u64 {
    static BORN: OnceLock<u64> = OnceLock::new();
    *BORN.get_or_init(crate::clock::now_secs)
}

/// Container ids of an earlier run that a chat of this run took back (Recovery's adopt).
pub(super) static ADOPTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Count these containers as this run's own from now on: they keep the machine up.
pub fn adopt(ids: &[String]) {
    ADOPTED.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).extend(ids.iter().cloned());
}

/// The [`working_containers`] that keep the machine up past its idle time: started by this
/// run (`StartedAt` at or after `born`) or adopted by it. One an earlier run left behind (it
/// was killed, or closed over a running machine) has no live owner and does not: the idle
/// stop ends it with the machine. A row with no start time counts (unknown is not orphaned).
// ponytail: compares the machine's clock with the PC's; a machine clock running behind could
// take a container started right after `born` for an older one. Label containers with the
// run's id if that ever shows.
pub fn holding_containers(ps_json: &str, born: u64, adopted: &HashSet<String>) -> usize {
    held_by(ps_json, born, run_id(), adopted).len()
}

/// The label an image run carries with [`run_id`]: whose run started it.
pub const RUN_LABEL: &str = "ducky.run";

/// This process's run of Ducky (pid and first-use time): unique per backend process, so a
/// container labelled with another id was started by a backend that is gone. `born` can't
/// tell that in a process that reached for the VM before the other backend started its
/// container (S9 `review_a_vm_left_running_stops`: walls_live's own long-lived process).
pub fn run_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        format!("{}-{nanos:x}", std::process::id())
    })
}

/// Each running container that keeps the machine up, with why (name, reason). Adopted ones
/// hold; one labelled [`RUN_LABEL`] holds only when it is this run's; an unlabelled one goes
/// by its start time, and an unreadable start time holds (unknown is not orphaned).
pub fn held_by(ps_json: &str, born: u64, run: &str, adopted: &HashSet<String>) -> Vec<(String, &'static str)> {
    working(ps_json)
        .iter()
        .filter_map(|c| {
            let name = c["Names"].as_array().and_then(|n| n.first()).and_then(Value::as_str).unwrap_or("?").to_string();
            let why = if c["Id"].as_str().is_some_and(|id| adopted.contains(id)) {
                "adopted by a chat of this run"
            } else if let Some(owner) = c["Labels"][RUN_LABEL].as_str() {
                if owner != run {
                    return None; // another backend's run, and that backend is gone
                }
                "started by this run"
            } else {
                match started_at(&c["StartedAt"]).unwrap_or(0) {
                    0 => "its start time is unknown",
                    started if started >= born => "started after this run reached for the VM",
                    _ => return None,
                }
            };
            Some((name, why))
        })
        .collect()
}

/// A container's `StartedAt` in unix seconds, as Podman writes it: a number (seconds, or
/// nanoseconds), a number in a string, or a date (`2026-12-17T10:00:00.5Z`, `+01:00`, or Go's
/// `2026-12-17 10:00:00.5 +0000 UTC`). None when it can't be read: the caller keeps it held.
pub fn started_at(v: &Value) -> Option<u64> {
    const NANOS: u64 = 100_000_000_000; // above this a "seconds" value is nanoseconds
    let secs = |n: u64| if n > NANOS { n / 1_000_000_000 } else { n };
    if let Some(n) = v.as_u64() {
        return Some(secs(n));
    }
    let text = v.as_str()?.trim();
    if let Ok(n) = text.parse::<u64>() {
        return Some(secs(n));
    }
    date_secs(text)
}

/// `YYYY-MM-DD[T ]hh:mm:ss[.frac][Z|±hh:mm|±hhmm][ UTC]` to unix seconds.
pub(super) fn date_secs(text: &str) -> Option<u64> {
    let num = |s: &str| s.parse::<i64>().ok();
    let (date, rest) = (text.get(..10)?, text.get(11..)?);
    if !matches!(text.as_bytes().get(10), Some(b'T' | b' ')) {
        return None;
    }
    let mut d = date.split('-');
    let (y, m, day) = (num(d.next()?)?, num(d.next()?)?, num(d.next()?)?);
    let (h, min, s) = (num(rest.get(..2)?)?, num(rest.get(3..5)?)?, num(rest.get(6..8)?)?);
    // After the seconds: an optional fraction, then the zone.
    let zone = rest[8..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit()).trim().trim_end_matches("UTC").trim();
    let offset = match zone {
        "" | "Z" => 0,
        z => {
            let sign = match z.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let digits: String = z[1..].chars().filter(char::is_ascii_digit).collect();
            (num(digits.get(..2)?)? * 3600 + num(digits.get(2..4)?)? * 60) * sign
        }
    };
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + min * 60 + s - offset).ok()
}

/// Sets the machine up when it is missing and leaves it running (S6.3 macOS registers its
/// own; Windows uses `windows::ensure_ready` without one). The last argument reports the
/// step it is on.
pub type SetUpHook = Box<dyn Fn(Os, &Paths, &str, &dyn Fn(&str)) -> VmResult<()> + Send + Sync>;
pub(super) static SET_UP_HOOK: OnceLock<SetUpHook> = OnceLock::new();

/// Replace the built-in setup (download, image, provisioning). First registration wins.
pub fn set_set_up_hook(hook: SetUpHook) -> bool {
    SET_UP_HOOK.set(hook).is_ok()
}

/// Run `work` to its end on its own small runtime, for at most `limit`. For plain threads
/// (no runtime entered): the timer is made INSIDE the runtime. Made outside, as an argument
/// to `block_on`, it panics with "there is no reactor running".
pub(in crate::sandbox::vm) fn block_limited<T>(limit: Duration, work: impl std::future::Future<Output = T>) -> VmResult<T> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| VmError::Refused {
        reason: format!("no runtime for the VM: {e}"),
        fix: "Try again; if it keeps failing, restart the PC.".into(),
    })?;
    rt.block_on(async { tokio::time::timeout(limit, work).await }).map_err(|_| VmError::TimedOut { after: limit })
}

pub struct PodmanDriver {
    pub which: Machine,
    pub os: Os,
    pub paths: Paths,
    pub machine: String,
}

impl PodmanDriver {
    pub fn new(os: Os, paths: Paths) -> PodmanDriver {
        PodmanDriver { which: Machine::Shared, os, machine: machine_for(os, &paths), paths }
    }

    pub fn for_this_ducky() -> PodmanDriver {
        PodmanDriver::new(Os::current(), Paths::this_ducky())
    }

    pub fn for_machine(which: &Machine) -> PodmanDriver {
        PodmanDriver { which: which.clone(), ..PodmanDriver::new(Os::current(), Paths::of(which)) }
    }

    pub(super) fn here(&self) -> Arc<Here> {
        here(self.bring_up_dir())
    }

    /// [`may_start`] for this machine. A change of the shared machine's disk is nothing to a
    /// chat's own one; a drive that is away or a move of the data folder is.
    pub(super) fn may_start(&self) -> VmResult<()> {
        match self.which {
            Machine::Shared => may_start(),
            Machine::Own(_) => start_gate(place::missing(), place::moving(), || Ok(())),
        }
    }

    /// The engine client folders every other machine of this Ducky runs on: they share the tools
    /// folder, so this one's update never removes them.
    pub(super) fn clients_of_others(&self) -> Vec<PathBuf> {
        let base = MachineOptions::this_ducky().data_dir;
        let roots = kept_machines().into_iter().map(|machine| machine.root(&base)).filter(|root| *root != self.paths.app_data);
        roots
            .filter_map(|root| upgrade::read_record(&upgrade::record_path(&root)))
            .flat_map(|record| std::iter::once(record.current.dir).chain(record.rollback.map(|client| client.dir)))
            .collect()
    }

    /// `podman.exe` of one unpacked client folder (`<tools>/podman-<version>`).
    pub(super) fn client_exe(client: &upgrade::Client) -> PathBuf {
        client.dir.join("usr").join("bin").join("podman.exe")
    }

    /// `machine_env` for `client`: the moved profile with that client's folder on PATH.
    pub(super) fn client_cmd(&self, client: &upgrade::Client) -> EngineCmd {
        let program = Self::client_exe(client);
        let bin = program.parent().map(Path::to_path_buf).unwrap_or_default();
        EngineCmd { env: super::super::windows::machine_env(&windows_data(&self.paths), &bin), program, first_args: Vec::new() }
    }

    /// `windows::ensure_ready`: the zip, the machine (made once, started when stopped), the
    /// one-folder mount, the host block, bridges and engine repair. Run on its own small
    /// runtime: the driver is called from plain threads.
    pub(super) fn windows_ready(&self) -> VmResult<()> {
        let refused = |reason: String| VmError::Refused { reason, fix: "Try again; if it keeps failing, restart the PC.".into() };
        // A removal outside this process took the name file: set up the machine this engine looks for.
        super::super::windows::keep_name(&windows_data(&self.paths), &self.machine);
        let answer = block_limited(SETUP_LIMIT, super::super::windows::at(self.paths.options(), super::super::windows::ensure_ready()))?;
        // The VM status shows Windows' safety flags (drives hidden, host blocked, bridges), ready or not.
        super::super::record_safety_of(&self.which, &answer);
        save_bring_up(&self.bring_up_dir(), &answer);
        match answer["ok"] == true {
            true => Ok(()),
            false => Err(refused(answer["error"].as_str().unwrap_or("Ducky's Podman machine did not come up").to_string())),
        }
    }

    /// `macos::setup_lima`: Lima downloaded first (pinned, hash-checked), then the machine
    /// made from Ducky's own template (one mount: the sandboxes folder) and the host block.
    /// On Linux the probe's KVM and QEMU check runs first: a PC that can't run the VM is told
    /// so with its fix, and nothing is downloaded or made.
    pub(super) fn lima_ready(&self) -> VmResult<()> {
        if self.os == Os::Linux {
            if let MachineState::Cannot { reason, fix } = state_from(self.os, &self.machine, &self.probe()) {
                return Err(VmError::Refused { reason, fix });
            }
        }
        let refused = |reason: String| VmError::Refused { reason, fix: "Try again; if it keeps failing, restart the computer.".into() };
        let answer = block_limited(patience(LIMA_SETUP_LIMIT), super::super::macos::setup_lima(&self.machine))?;
        super::super::record_safety_of(&self.which, &answer);
        save_bring_up(&self.bring_up_dir(), &answer);
        match answer["ok"] == true {
            true => Ok(()),
            false => Err(refused(answer["error"].as_str().unwrap_or("Ducky's Lima machine did not come up").to_string())),
        }
    }

    /// Where this machine's bring-up lock and last answer live: this Ducky's own data, so two
    /// installs (two machines) never wait on each other.
    pub(in crate::sandbox::vm) fn bring_up_dir(&self) -> PathBuf {
        self.paths.app_data.join("vm").join(format!("bring-up-{}", self.machine))
    }

    /// `/ducky/data` shows this Ducky's sandboxes folder inside rootless Podman (Windows: the
    /// folder's mount marker). Lima mounts its one folder from the machine's own template.
    pub(super) fn folder_shown(&self) -> bool {
        if self.os != Os::Windows {
            return true;
        }
        // `windows::mount_data` writes this marker into the folder before mounting it, so the
        // machine sees it only when `/ducky/data` is this folder.
        let Some(marker) = super::super::super::wsl::mount_marker(&super::super::super::paths::root()) else { return true };
        let Some(name) = marker.file_name().map(|n| n.to_string_lossy().into_owned()) else { return true };
        let inside = format!("{}/{name}", super::super::paths::MACHINE_ROOT);
        marker.is_file() && self.run_tool(&["machine", "ssh", self.machine.as_str(), "podman", "unshare", "test", "-e", inside.as_str()], CALL_LIMIT).is_ok_and(|ran| ran.ok)
    }

    /// Up for this Ducky: ready and its folder shown. Then the last bring-up's safety flags
    /// (another process's, saved beside the lock) are this process's too.
    pub(super) fn up_here(&self) -> bool {
        let up = state_from(self.os, &self.machine, &self.probe()) == MachineState::Ready && self.folder_shown();
        if up {
            if let Some(answer) = saved_bring_up(&self.bring_up_dir()) {
                super::super::record_safety_of(&self.which, &answer);
            }
        }
        up
    }

    pub(super) fn run_tool<S: AsRef<str>>(&self, args: &[S], limit: Duration) -> VmResult<Ran> {
        // Only set-up downloads Lima: every other call looks, and says so when it is not there.
        if self.os.lima() && !self.paths.limactl().is_file() {
            return Err(VmError::Refused { reason: super::super::macos::NOT_SET_UP.into(), fix: "Set the VM up from the sandbox tab.".into() });
        }
        run_limited(machine_tool(self.os, &self.paths).command(args), limit)
    }

    pub(super) fn must(&self, what: &str, ran: VmResult<Ran>) -> VmResult<()> {
        match ran? {
            Ran { ok: true, .. } => Ok(()),
            Ran { stderr, stdout, .. } => {
                let said = if stderr.trim().is_empty() { stdout } else { stderr };
                Err(VmError::Refused {
                    reason: format!("{what} failed: {}", said.trim()),
                    fix: "Try again; if it keeps failing, restart the PC.".into(),
                })
            }
        }
    }

    pub(super) fn wsl(&self) -> Wsl {
        let ask = |limit| {
            let mut cmd = Command::new("wsl.exe");
            no_window(&mut cmd).arg("--status");
            run_with_code(cmd, limit)
        };
        wsl_asked(ask, wsl::wsl_exe().is_file(), wsl::ASK_AGAIN)
    }

    /// WSL's own word on Ducky's distro. Reads lists only: it boots nothing.
    pub(super) fn distro_word(&self) -> DistroWord {
        let distro = format!("podman-{}", self.machine);
        let ask = |args: &[&str]| {
            let mut cmd = Command::new(super::super::super::wsl::wsl_exe());
            no_window(&mut cmd).args(args).env("WSL_UTF8", "1");
            run_limited(cmd, CALL_LIMIT)
        };
        distro_word(&distro, &ask(&["--list", "--verbose"])).unwrap_or_else(|| running_word(&distro, &ask(&["--list", "--running", "--quiet"])))
    }

    /// `podman info`: (it answered, it ended with an error).
    pub(super) fn info(&self) -> (bool, bool) {
        let cmd = podman(self.os, &self.paths, &self.machine).command(&["info", "--format", "json"]);
        run_limited(cmd, CALL_LIMIT).map_or((false, false), |r| (r.ok, !r.ok && !r.stderr.trim().is_empty()))
    }
}

/// [`Here::looking`] covers this process only: a look of another Ducky can still boot the distro right
/// after its stop, and whoever copies or swaps its disk next finds it in use. Ended again until
/// two looks find it off. True: it was back.
pub(super) fn end_while_back(back: &dyn Fn() -> bool, end: &dyn Fn() -> bool, pause: Duration) -> bool {
    let (mut was, mut off) = (false, 0);
    for _ in 0..10 {
        std::thread::sleep(pause);
        if back() {
            (was, off) = (true, 0);
            end();
        } else {
            off += 1;
            if off == 2 {
                break;
            }
        }
    }
    was
}

impl Driver for PodmanDriver {
    fn probe(&self) -> Probes {
        let mut p = Probes::default();
        let here = self.here();
        match self.os {
            Os::Windows => {
                p.wsl = Some(self.wsl());
                if p.wsl == Some(Wsl::VirtualizationOff) {
                    // The BIOS is only one of four reasons, each with its own fix.
                    p.no_vm = crate::sandbox::check::why_no_vm();
                }
                if p.wsl != Some(Wsl::Ready) {
                    return p;
                }
                p.tool = podman(self.os, &self.paths, &self.machine).program.is_file();
                if !p.tool {
                    return p;
                }
                let _looking = here.looking.read().unwrap_or_else(|p| p.into_inner());
                p.machines = self.run_tool(&["machine", "list", "--format", "json"], CALL_LIMIT).ok().filter(|r| r.ok).map(|r| r.stdout);
            }
            // KVM and QEMU first (files only): without them no Lima call runs.
            Os::Linux => {
                p.arm = super::super::kvm::arm();
                p.kvm = Some(super::super::kvm::allowed(super::super::kvm::kvm(), slow_vm::on()));
                p.qemu_missing = super::super::kvm::qemu_missing(p.arm, std::env::var_os("PATH").as_deref());
                p.distro = super::super::kvm::distro();
                if p.kvm != Some(super::super::kvm::Kvm::Ready) || !p.qemu_missing.is_empty() {
                    return p;
                }
                p.tool = self.paths.limactl().is_file();
                if !p.tool {
                    return p;
                }
                p.machines = self.run_tool(&["list", "--json"], CALL_LIMIT).ok().filter(|r| r.ok).map(|r| r.stdout);
            }
            Os::MacOs => {
                let mut sw = Command::new("sw_vers");
                no_window(&mut sw);
                sw.arg("-productVersion");
                p.macos_major = run_limited(sw, CALL_LIMIT).ok().and_then(|r| r.stdout.trim().split('.').next()?.parse().ok());
                if p.macos_major.is_some_and(|m| m < 13) {
                    return p;
                }
                p.tool = self.paths.limactl().is_file();
                if !p.tool {
                    return p;
                }
                p.machines = self.run_tool(&["list", "--json"], CALL_LIMIT).ok().filter(|r| r.ok).map(|r| r.stdout);
            }
        }
        let running = p.machines.as_deref().and_then(|j| listed(self.os, j)).unwrap_or_default().iter().find(|m| m.name == self.machine).and_then(|m| m.running);
        match running {
            Some(true) => (p.info_ok, p.info_refused) = self.info(),
            Some(false) if self.os == Os::Windows => {
                here.mount_asked.store(false, std::sync::atomic::Ordering::SeqCst);
                p.distro_word = Some(self.distro_word());
            }
            _ => {}
        }
        p
    }

    fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()> {
        self.may_start()?;
        self.forget_volumes();
        if let Some(hook) = SET_UP_HOOK.get() {
            return hook(self.os, &self.paths, &self.machine, progress);
        }
        progress("making the machine");
        let bring_up = || match self.os {
            Os::Windows => self.windows_ready(),
            Os::MacOs | Os::Linux => self.lima_ready(),
        };
        one_bring_up(&self.bring_up_dir(), patience(BRING_UP_WAIT), &|| self.up_here(), &bring_up).map(drop)
    }

    fn start(&self) -> VmResult<()> {
        self.may_start()?;
        self.forget_volumes();
        let bring_up = || match self.os {
            // Its start also repairs the mount, host block, bridges and engine.
            Os::Windows => self.windows_ready(),
            Os::MacOs | Os::Linux => {
                let ran = self.run_tool(&super::super::macos::start_args(&self.machine, None), patience(LIMA_START_LIMIT));
                self.must("limactl start", ran)
            }
        };
        one_bring_up(&self.bring_up_dir(), patience(BRING_UP_WAIT), &|| self.up_here(), &bring_up).map(drop)
    }

    fn stop(&self) -> VmResult<()> {
        match self.os {
            Os::Windows => {
                let here = self.here();
                let _alone = here.looking.write().unwrap_or_else(|p| p.into_inner());
                here.mount_asked.store(false, std::sync::atomic::Ordering::SeqCst);
                // Meant to stop: nothing noted before it comes back by itself.
                super::super::windows::at_once(self.paths.options(), super::super::windows::forget_stopped);
                let ran = self.run_tool(&["machine", "stop", &self.machine], CALL_LIMIT);
                // Ducky's own distro, never another one or all of WSL.
                let end = || {
                    let mut wsl = Command::new("wsl.exe");
                    no_window(&mut wsl).args(own_distro_end_args(&self.machine));
                    run_limited(wsl, CALL_LIMIT).is_ok_and(|ran| ran.ok)
                };
                // A stop that hung or failed leaves WSL holding the machine's disk.
                self.must("podman machine stop", ran).or_else(|error| if end() { Ok(()) } else { Err(error) })?;
                // One that another Ducky starts for its own work stays up.
                let back = || !self.bringing_up_elsewhere() && self.distro_word() == DistroWord::Running;
                if end_while_back(&back, &end, Duration::from_secs(1)) {
                    eprintln!("sandbox_vm: pid {} the VM was up again right after its stop and was stopped once more", std::process::id());
                }
                Ok(())
            }
            Os::MacOs | Os::Linux => {
                let ran = self.run_tool(&["stop", &self.machine], CALL_LIMIT);
                // A half-started instance (its SSH never came up) won't stop politely.
                self.must("limactl stop", ran).or_else(|_| {
                    let ran = self.run_tool(&["stop", "--force", &self.machine], CALL_LIMIT);
                    self.must("limactl stop --force", ran)
                })
            }
        }
    }

    // ponytail: asked once until the machine is seen off; a later remount by another process
    // isn't noticed. A false sends one start (`windows_ready` mounts this folder and keeps a
    // machine on that another program booted), never a start per job.
    fn mounted_here(&self) -> bool {
        if self.os != Os::Windows || self.here().mount_asked.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return true;
        }
        // Asked under the engine's own lock: never waits here. Several processes that each
        // find another folder mounted meet at the start's machine-wide lock (`one_bring_up`),
        // where all but the first find it mounted and do nothing.
        let shown = self.folder_shown();
        if !shown {
            tracing::info!(target: "sandbox_vm", pid = std::process::id(), folder = %super::super::super::paths::root().display(), machine = %self.machine, "the VM shows another sandboxes folder at /ducky/data: one start mounts this one");
        }
        shown
    }

    fn note_volumes(&self) {
        let listed = run_limited(podman(self.os, &self.paths, &self.machine).command(&["volume", "ls", "--format", "json"]), NOTE_LIMIT);
        let held = listed.ok().filter(|ran| ran.ok).and_then(|ran| super::super::super::volumes::engine_volumes(&ran.stdout).ok());
        let names = held.map(|held| held.into_iter().map(|volume| volume.name).collect::<Vec<_>>());
        if !names.is_some_and(|names| super::super::at_stop::write(&self.paths.app_data, &self.machine, &names).is_ok()) {
            self.forget_volumes();
        }
    }

    fn forget_volumes(&self) {
        super::super::at_stop::forget(&self.paths.app_data, &self.machine);
    }

    fn note_user(&self) {
        note_user_in(&self.here().user, &self.bring_up_dir());
    }

    fn let_go(&self) {
        drop(self.here().user.lock().unwrap_or_else(|p| p.into_inner()).take());
    }

    fn others_use(&self) -> bool {
        others_use_in(&self.here().user, &self.bring_up_dir())
    }

    fn bringing_up_elsewhere(&self) -> bool {
        bring_up_running(&self.bring_up_dir())
    }

    fn containers(&self) -> VmResult<String> {
        let cmd = podman(self.os, &self.paths, &self.machine).command(&["ps", "--format", "json"]);
        match run_limited(cmd, CALL_LIMIT)? {
            Ran { ok: true, stdout, .. } => Ok(stdout),
            Ran { stderr, .. } => Err(VmError::Refused { reason: format!("podman ps failed: {}", stderr.trim()), fix: "Try again.".into() }),
        }
    }

    fn upgrade_target(&self) -> Option<Upgrade<'_>> {
        // Only Windows runs a client outside the machine.
        if self.os != Os::Windows {
            return None;
        }
        use super::super::super::runtimes;
        let picked = runtimes::select_in(runtimes::manifests(), "podman", runtimes::Target::current(), &self.paths.tools_root).ok()?;
        // A pin not unpacked yet is fetched by `windows::ensure_ready`; nothing to move to.
        let runtimes::Selection::Installed(spec, folder) = picked else { return None };
        Some(Upgrade {
            pinned: upgrade::Client { version: spec.version.to_string(), dir: folder },
            record: upgrade::record_path(&self.paths.app_data),
            machine: Box::new(WinMachine { driver: self }),
        })
    }

    #[allow(clippy::disallowed_methods)] // one small file
    fn switched(&self, record: &upgrade::Record) {
        // The program lookup reads `podman-exe`: point it at the new client.
        let exe = Self::client_exe(&record.current);
        let _ = std::fs::write(windows_data(&self.paths).join("podman-exe"), exe.to_string_lossy().as_bytes());
        // `switch` only moved after recovery was verified.
        upgrade::remove_old(&self.paths.tools_root, "podman", record, &self.clients_of_others(), true);
    }

    /// The shared machine is what every sandbox needs: only one more is refused.
    fn room(&self) -> VmResult<()> {
        if self.which == Machine::Shared {
            return Ok(());
        }
        let free_mb = crate::proc::memory().1 / (1024 * 1024);
        super::super::budget::room_for_one_more(free_mb).map_err(|reason| VmError::Refused { reason, fix: "Close a program or stop another machine, then try again.".into() })
    }

    fn set_up_before(&self) -> bool {
        match self.os {
            // `windows.rs`'s marker that its machine was made: a stat, no process.
            Os::Windows => super::super::windows::at_once(self.paths.options(), super::super::windows::machine_exists),
            Os::MacOs | Os::Linux => self.paths.lima_home.join(&self.machine).is_dir(),
        }
    }
}

/// `wsl.exe` arguments that end Ducky's own machine distro (`podman-<machine>`, as Podman
/// names it): only that distro, never another one or all of WSL.
pub fn own_distro_end_args(machine: &str) -> [String; 2] {
    ["--terminate".into(), format!("podman-{machine}")]
}

/// Ducky's Windows machine as `upgrade::switch` drives it.
pub(super) struct WinMachine<'a> {
    pub(super) driver: &'a PodmanDriver,
}

impl upgrade::Machine for WinMachine<'_> {
    /// A box, stack, build or saved container runs.
    fn busy(&self) -> bool {
        match self.driver.containers() {
            Ok(ps) => running_containers(&ps) > 0,
            // No answer in time: something may run, so the update waits.
            Err(error) => matches!(error, VmError::TimedOut { .. }),
        }
    }

    fn recovery_verified(&self) -> bool {
        recovery_ok(RECOVERY_CHECK.get().copied(), || {
            let cmd = podman(self.driver.os, &self.driver.paths, &self.driver.machine).command(&["volume", "ls", "--format", "json"]);
            // Can't ask (machine stopped): not known, so the update waits.
            run_limited(cmd, CALL_LIMIT).ok().filter(|r| r.ok).and_then(|r| ducky_volumes(&r.stdout))
        })
    }

    fn stop(&mut self) -> Result<(), String> {
        // A machine that could not be started again is not stopped for an update.
        self.driver.may_start().map_err(|e| e.to_string())?;
        match self.driver.stop() {
            Ok(()) => Ok(()),
            // Already stopped counts as stopped; a machine that doesn't say so may still run.
            Err(_) if matches!(state_from(self.driver.os, &self.driver.machine, &self.driver.probe()), MachineState::Stopped | MachineState::NotSetUp) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn start_with(&mut self, client: &upgrade::Client) -> Result<(), String> {
        self.driver.may_start().map_err(|e| e.to_string())?;
        self.driver.forget_volumes();
        let args = super::super::windows::start_args(&self.driver.machine);
        let _held = super::super::docker_name::held_for(&args);
        match run_limited(self.driver.client_cmd(client).command(&args), START_LIMIT) {
            Ok(Ran { ok: true, .. }) => Ok(()),
            Ok(Ran { stderr, stdout, .. }) => Err(if stderr.trim().is_empty() { stdout } else { stderr }.trim().to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn info_ok(&mut self, client: &upgrade::Client) -> bool {
        let mut cmd = self.driver.client_cmd(client);
        cmd.env.push(("CONTAINER_CONNECTION".into(), self.driver.machine.clone()));
        run_limited(cmd.command(&["info", "--format", "json"]), CALL_LIMIT).is_ok_and(|r| r.ok)
    }
}
