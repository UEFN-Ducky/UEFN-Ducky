//! What the machine says about itself: the questions, their time limits and the answer in words.

use super::*;

// ---------------------------------------------------------------- state

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wsl {
    Ready,
    Missing,
    VirtualizationOff,
    /// `wsl --status` gave no answer in time, or its service failed: nothing is known.
    NoAnswer,
}

/// What WSL itself says about Ducky's distro.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistroWord {
    Running,
    Stopped,
    /// No answer, a late one, a cut-off one or an error.
    Unread,
}

/// Facts gathered by `Driver::probe`; `state_from` turns them into a state without I/O.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Probes {
    /// Podman (Windows) or Ducky's limactl (macOS, Linux) is there.
    pub tool: bool,
    /// `podman machine list --format json` (Windows) or `limactl list --json` (macOS, Linux).
    pub machines: Option<String>,
    /// `podman info` answered.
    pub info_ok: bool,
    /// `podman info` ended with an error: an answer, unlike one that never came.
    pub info_refused: bool,
    /// WSL's own word, asked when Podman says the machine is off (Windows). Podman says so too
    /// when its own question to WSL failed.
    pub distro_word: Option<DistroWord>,
    /// `wsl --status` (Windows).
    pub wsl: Option<Wsl>,
    /// Why Windows runs no VM and its fix, when it says (`check::why_no_vm`).
    pub no_vm: Option<(String, String)>,
    /// `sw_vers -productVersion`'s major (macOS).
    pub macos_major: Option<u32>,
    /// `/etc/os-release`'s `ID` and `ID_LIKE` (Linux).
    pub distro: Option<String>,
    /// `/dev/kvm` for this account (Linux). None: not looked at, so not usable.
    pub kvm: Option<super::super::kvm::Kvm>,
    /// The QEMU programs Lima needs that are not on PATH (Linux).
    pub qemu_missing: Vec<String>,
    /// This CPU is Arm (Linux: which QEMU the fix names).
    pub arm: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachineState {
    Ready,
    /// Only on a clear word that it is off.
    Stopped,
    /// On, and its engine clearly refuses. A start repairs it once that lasts ([`REFUSES_FOR`]).
    EngineDown,
    /// No readable answer (a busy PC). Nothing is started, stopped or cleaned because of it.
    Unknown,
    NotSetUp,
    Cannot { reason: String, fix: String },
}

impl MachineState {
    pub fn engine_state(&self) -> EngineState {
        match self {
            MachineState::Ready => EngineState::Ready,
            // A job may ask for it: that repairs an engine that stays down.
            MachineState::Stopped | MachineState::EngineDown => EngineState::Sleeping,
            MachineState::Unknown => EngineState::Refused { reason: NOT_ANSWERING.into(), fix: TRY_AGAIN.trim_end_matches('.').into() },
            MachineState::NotSetUp => EngineState::Absent,
            MachineState::Cannot { reason, fix } => EngineState::Refused { reason: reason.clone(), fix: fix.clone() },
        }
    }
}

pub(super) fn cannot(reason: impl Into<String>, fix: impl Into<String>) -> MachineState {
    MachineState::Cannot { reason: reason.into(), fix: fix.into() }
}

/// The fix for a Linux without Podman, by distribution.
pub fn install_podman_fix(distro: Option<&str>) -> String {
    let ids = distro.unwrap_or_default().to_lowercase();
    let has = |id: &str| ids.split_whitespace().any(|w| w == id);
    let line = if has("ubuntu") || has("debian") {
        "sudo apt install podman"
    } else if has("fedora") || has("rhel") || has("centos") || has("rocky") || has("almalinux") {
        "sudo dnf install podman"
    } else if has("arch") || has("manjaro") {
        "sudo pacman -S podman"
    } else if has("opensuse") || has("suse") || has("opensuse-tumbleweed") || has("opensuse-leap") {
        "sudo zypper install podman"
    } else if has("alpine") {
        "sudo apk add podman"
    } else {
        return "Install podman with your distribution's package manager, then try again.".into();
    };
    format!("Install podman: {line}")
}

/// One machine from a machine list: its name, whether it runs, and what kind it is.
pub(super) struct Listed {
    pub(super) name: String,
    /// None: the list doesn't say.
    pub(super) running: Option<bool>,
    pub(super) kind: Option<String>,
}

/// The machines in a list; None when it is empty text or cut off, which is no list without
/// machines (`[]`; limactl prints nothing then).
pub(super) fn listed(os: Os, json: &str) -> Option<Vec<Listed>> {
    // podman: one array. limactl: one object per line (newer versions may print an array).
    let values: Vec<Value> = match serde_json::from_str::<Value>(json.trim()) {
        Ok(Value::Array(items)) => items,
        Ok(one @ Value::Object(_)) => vec![one],
        _ if os.lima() => json.lines().map(str::trim).filter(|l| l.starts_with(['{', '['])).map(|l| serde_json::from_str::<Value>(l).ok()).collect::<Option<Vec<Value>>>()?,
        _ => return None,
    };
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let all = values
        .iter()
        .filter_map(|v| match os {
            Os::MacOs | Os::Linux => Some(Listed {
                name: text(v, "name")?,
                running: text(v, "status").filter(|s| !s.is_empty()).map(|s| s == "Running"),
                kind: Some("lima".into()),
            }),
            _ => Some(Listed {
                name: text(v, "Name")?,
                running: v.get("Running").and_then(Value::as_bool),
                kind: text(v, "VMType"),
            }),
        })
        .collect();
    Some(all)
}

/// What `wsl --status` says; None when its answer is unclear. `there`: wsl.exe is on this PC.
pub(super) fn wsl_from(status: &VmResult<Ran>, there: bool) -> Option<Wsl> {
    let ran = match status {
        Ok(ran) => ran,
        Err(VmError::TimedOut { .. }) => return Some(Wsl::NoAnswer),
        // Windows could not start it (no memory left): not a PC without WSL.
        Err(_) => return Some(if there { Wsl::NoAnswer } else { Wsl::Missing }),
    };
    let said = format!("{}\n{}", ran.stdout, ran.stderr).to_lowercase();
    if said.contains("virtualization") || said.contains("virtual machine platform") || said.contains("hcs_e_hyperv_not_installed") {
        Some(Wsl::VirtualizationOff)
    } else if ran.ok {
        Some(Wsl::Ready)
    } else {
        wsl::refusal(&said).map(|refusal| match refusal {
            wsl::Refusal::NotInstalled => Wsl::Missing,
            wsl::Refusal::Error => Wsl::NoAnswer,
        })
    }
}

/// `ask` runs `wsl --status` within the time it is given. Only an unclear answer is asked for
/// again ([`wsl::Unclear`]); all asks together stay within [`CALL_LIMIT`].
pub(super) fn wsl_asked(mut ask: impl FnMut(Duration) -> VmResult<(Ran, Option<i32>)>, there: bool, pause: Duration) -> Wsl {
    let began = Instant::now();
    let mut unclear = wsl::Unclear::new();
    loop {
        let (status, code) = match ask(CALL_LIMIT.saturating_sub(began.elapsed())) {
            Ok((ran, code)) => (Ok(ran), code),
            Err(error) => (Err(error), None),
        };
        if let Some(word) = wsl_from(&status, there) {
            return word;
        }
        let said = status.map(|ran| format!("{}\n{}", ran.stdout, ran.stderr)).unwrap_or_default();
        match unclear.heard(&said, code) {
            wsl::Next::Ask => std::thread::sleep(pause),
            wsl::Next::Missing => return Wsl::Missing,
            wsl::Next::NoAnswer => return Wsl::NoAnswer,
        }
    }
}

/// `distro`'s state in a `wsl --list --verbose` answer: `* name  Stopped  2`. A row is whole when
/// it ends in its version. None: the state is in a language that isn't read here, so
/// [`running_word`] is asked.
pub(super) fn distro_word(distro: &str, list: &VmResult<Ran>) -> Option<DistroWord> {
    let Ok(ran) = list else { return Some(DistroWord::Unread) };
    if !ran.ok {
        // WSL's own code for a PC with no distro at all; any other error says nothing.
        let none = format!("{}{}", ran.stdout, ran.stderr).to_uppercase().contains("WSL_E_DEFAULT_DISTRO_NOT_FOUND");
        return Some(if none { DistroWord::Stopped } else { DistroWord::Unread });
    }
    let rows: Vec<Vec<&str>> = ran
        .stdout
        .lines()
        .map(|line| line.trim().trim_start_matches(['\u{feff}', '*']).split_whitespace().collect::<Vec<_>>())
        .filter(|words| !words.is_empty())
        .collect();
    let whole = |words: &[&str]| words.len() >= 3 && matches!(words[words.len() - 1], "1" | "2");
    match rows.iter().find(|words| words[0] == distro) {
        Some(words) if whole(words) => match words[1].to_lowercase().as_str() {
            "running" => Some(DistroWord::Running),
            "stopped" => Some(DistroWord::Stopped),
            "installing" | "uninstalling" | "converting" => Some(DistroWord::Unread),
            _ => None,
        },
        Some(_) => Some(DistroWord::Unread),
        // Gone from a list that came whole: nothing of it runs.
        None => Some(if rows.last().is_some_and(|words| whole(words)) { DistroWord::Stopped } else { DistroWord::Unread }),
    }
}

/// The same from `wsl --list --running --quiet`: names only, in every language. With none
/// running WSL fails with a sentence; a real error carries its code.
pub(super) fn running_word(distro: &str, list: &VmResult<Ran>) -> DistroWord {
    let Ok(ran) = list else { return DistroWord::Unread };
    if ran.stdout.lines().any(|line| line.trim().trim_matches('\u{feff}') == distro) {
        return DistroWord::Running;
    }
    let said = format!("{}{}", ran.stdout, ran.stderr).to_lowercase();
    if said.trim().is_empty() || (!ran.ok && (said.contains("wsl/") || said.contains("0x8"))) {
        DistroWord::Unread
    } else {
        DistroWord::Stopped
    }
}

/// The state of Ducky's machine `name` from what `probes` found. No I/O.
pub fn state_from(os: Os, name: &str, probes: &Probes) -> MachineState {
    match os {
        Os::Windows => match probes.wsl {
            Some(Wsl::Missing) | None => cannot(
                "WSL 2 is not installed on this PC",
                "Open PowerShell as administrator, run `wsl --install --no-distribution`, then restart the PC.",
            ),
            Some(Wsl::VirtualizationOff) => match &probes.no_vm {
                Some((reason, fix)) => cannot(reason.clone(), fix.clone()),
                None => cannot(
                    "virtualization is turned off on this PC",
                    "Turn on virtualization (Intel VT-x or AMD-V/SVM) in the PC's BIOS/UEFI settings, then restart the PC.",
                ),
            },
            Some(Wsl::NoAnswer) => MachineState::Unknown,
            Some(Wsl::Ready) => machine_state(os, name, probes),
        },
        // Lima with QEMU needs KVM and the PC's QEMU; without them nothing offers a set-up and
        // no job starts. Never the PC's own Podman instead.
        Os::Linux => {
            use super::super::kvm::{self, Kvm};
            match probes.kvm {
                None | Some(Kvm::Missing) => cannot(kvm::KVM_MISSING, kvm::KVM_MISSING_FIX),
                Some(Kvm::NoAccess) => cannot(kvm::KVM_NO_ACCESS, kvm::KVM_NO_ACCESS_FIX),
                Some(Kvm::Ready) if !probes.qemu_missing.is_empty() => cannot(kvm::qemu_reason(&probes.qemu_missing), kvm::install_qemu_fix(probes.distro.as_deref(), probes.arm)),
                Some(Kvm::Ready) => machine_state(os, name, probes),
            }
        }
        Os::MacOs => match probes.macos_major {
            Some(major) if major < 13 => cannot(
                format!("macOS {major} is too old for the sandbox VM"),
                "Update to macOS 13 (Ventura) or newer.",
            ),
            _ => machine_state(os, name, probes),
        },
    }
}

pub(super) fn machine_state(os: Os, name: &str, probes: &Probes) -> MachineState {
    if !probes.tool {
        return MachineState::NotSetUp;
    }
    // No list is not a list without the machine: that one would set it up again.
    let Some(all) = probes.machines.as_deref().and_then(|j| listed(os, j)) else {
        return MachineState::Unknown;
    };
    let Some(ours) = all.iter().find(|m| m.name == name) else {
        return MachineState::NotSetUp;
    };
    // Full identity before reuse: same name and the kind Ducky makes.
    let want = if os.lima() { "lima" } else { "wsl" };
    if ours.kind.as_deref().is_some_and(|k| !k.eq_ignore_ascii_case(want)) {
        let rm = if os.lima() { format!("limactl delete {name}") } else { format!("podman machine rm {name}") };
        return cannot(format!("a machine named {name} exists but is not Ducky's"), format!("Remove it ({rm}), then try again."));
    }
    match ours.running {
        Some(true) if probes.info_ok => MachineState::Ready,
        Some(true) if probes.info_refused => MachineState::EngineDown,
        Some(false) if os.lima() => MachineState::Stopped,
        Some(false) => match probes.distro_word {
            Some(DistroWord::Stopped) => MachineState::Stopped,
            // WSL runs it, Podman doesn't see its services.
            Some(DistroWord::Running) => MachineState::EngineDown,
            Some(DistroWord::Unread) | None => MachineState::Unknown,
        },
        Some(true) | None => MachineState::Unknown,
    }
}

// ---------------------------------------------------------------- running commands

/// Ends the child (and stops waiting for it) when dropped: no engine command outlives
/// its caller.
pub(super) struct KillOnDrop(pub(super) Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub(super) fn text_of(bytes: &[u8]) -> String {
    // `wsl.exe` writes UTF-16LE.
    if bytes.len() >= 2 && bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count() * 2 >= bytes.len() / 2 {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        return String::from_utf16_lossy(&units).replace('\u{feff}', "");
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Run `cmd` with a time limit; past it the program is killed.
pub fn run_limited(cmd: Command, limit: Duration) -> VmResult<Ran> {
    run_with_code(cmd, limit).map(|(ran, _)| ran)
}

/// [`run_limited`], with the exit code (None: it was ended from outside).
pub fn run_with_code(mut cmd: Command, limit: Duration) -> VmResult<(Ran, Option<i32>)> {
    no_window(&mut cmd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let program = cmd.get_program().to_string_lossy().into_owned();
    let child = cmd
        .spawn()
        .map_err(|e| VmError::Refused { reason: format!("{program} did not start: {e}"), fix: "Try again; if it keeps failing, reinstall the sandbox VM.".into() })?;
    let mut child = KillOnDrop(child);
    let drain = Drained::read;
    let out = drain(child.0.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.0.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let started = Instant::now();
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= limit => return Err(VmError::TimedOut { after: limit }),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(VmError::Refused { reason: format!("{program}: {e}"), fix: "Try again.".into() }),
        }
    };
    // The program ended, but a process it left behind can hold its pipes open for good (`limactl`
    // runs ssh with ControlPersist: a new ssh master keeps stderr). The pipes get the rest of
    // the limit, then what they said so far is the answer: a call never outlives its limit.
    let rest = limit.saturating_sub(started.elapsed()).max(WAIT_SLICE);
    let stdout = text_of(&out.within(rest));
    let stderr = text_of(&err.within(rest));
    Ok((Ran { ok: status.success(), stdout, stderr }, status.code()))
}

/// One pipe read on its own thread, chunk by chunk, so a reader still blocked gives up what it has.
pub(super) struct Drained {
    pub(super) said: Arc<Mutex<Vec<u8>>>,
    pub(super) ended: std::sync::mpsc::Receiver<()>,
}

impl Drained {
    pub(super) fn read(pipe: Option<Box<dyn Read + Send>>) -> Drained {
        let said = Arc::new(Mutex::new(Vec::new()));
        let (tell, ended) = std::sync::mpsc::channel();
        let into = Arc::clone(&said);
        std::thread::spawn(move || {
            if let Some(mut pipe) = pipe {
                let mut chunk = [0u8; 8192];
                while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                    into.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&chunk[..n]);
                }
            }
            let _ = tell.send(());
        });
        Drained { said, ended }
    }

    /// Everything once the pipe closed, or what came within `wait`.
    pub(super) fn within(&self, wait: Duration) -> Vec<u8> {
        let _ = self.ended.recv_timeout(wait);
        self.said.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}
