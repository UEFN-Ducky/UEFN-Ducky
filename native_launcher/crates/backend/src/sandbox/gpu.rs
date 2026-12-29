//! GPU access per project (off until turned on).
//!
//! Only an NVIDIA card on Windows works: WSL shares it with Ducky's machine as `/dev/dxg` and
//! puts the driver's Linux half under `/usr/lib/wsl`. Every other case answers one plain
//! sentence. Looking never wakes the machine: a sleeping one answers `asleep`, with the card
//! it had when it last ran.
//!
//! The yes belongs to the chat that owns the project's sandbox, as in `devices`, and only the
//! person gives it, in the tab. The first yes installs NVIDIA's pinned container toolkit in
//! Ducky's own machine and writes the CDI file Podman reads `nvidia.com/gpu=all` from.

#![allow(clippy::disallowed_methods)] // disk work is sync code only: `tab` wraps it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::panel::refusal;
use super::vm::engine::{self, Os};
use super::vm::{self, EngineState};
use crate::api::Api;

type Fields = Map<String, Value>;

/// How long a look inside a running machine may take, and the whole install (an 8 MB download).
const LOOK_LIMIT: Duration = Duration::from_secs(30);
const SET_UP_LIMIT: Duration = Duration::from_secs(10 * 60);

const ON_LINUX: &str = "Ducky's containers run in a virtual machine on Linux, and that machine has no GPU, so containers can't use this PC's card.";
/// Also the reason in `platform_notice`.
pub const ON_MAC: &str = "Ducky's containers run in a virtual machine on a Mac, and Apple's virtualization, which runs it, shares no GPU for computing with Linux.";
const NO_VM: &str = "Ducky's Linux VM isn't set up on this PC, so there is nothing to look for a GPU in yet.";
const NO_DXG: &str = "Windows shares no GPU with Ducky's Linux VM.";
const NO_DXG_FIX: &str = "Install the graphics card's newest Windows driver, update WSL in the Sandbox tab, then look again.";
const NO_NVIDIA: &str = "Windows shares a GPU, but it has no NVIDIA driver for Linux. Only NVIDIA cards work in containers.";
const NO_NVIDIA_FIX: &str = "With an NVIDIA card, install its newest Windows driver, then look again.";
const ASLEEP: &str = "Ducky's Linux VM is asleep. It is not woken to look for a GPU.";
/// What an agent's call gets.
pub const ONLY_YOU: &str = "Only the person can allow the GPU for this project; nothing was changed.";
const WHERE: &str = "Ask the person to open the Sandbox tab, this project's Details, GPU.";

// ── NVIDIA's container toolkit, inside Ducky's machine ──────────────────────

/// `nvidia-ctk` and `nvidia-cdi-hook`, without the runtime for Docker. Checked by its SHA-256:
/// NVIDIA signs its package list, not the packages.
const TOOLKIT: &str = "1.20.0-1";
const TOOLKIT_PACKAGE: &str = "nvidia-container-toolkit-base";
/// The build for each processor as `uname -m` names it: (processor, address, SHA-256). The
/// machine says which it is, so an x64 Ducky emulated on an ARM PC still takes the ARM one.
const TOOLKITS: [(&str, &str, &str); 2] = [
    ("x86_64", "https://nvidia.github.io/libnvidia-container/stable/rpm/x86_64/nvidia-container-toolkit-base-1.20.0-1.x86_64.rpm", "4598d94a3fe12a38fb865c293d36f2ac73cd909724fdbbf2a33890d2e5db6207"),
    ("aarch64", "https://nvidia.github.io/libnvidia-container/stable/rpm/aarch64/nvidia-container-toolkit-base-1.20.0-1.aarch64.rpm", "cf46a818840169a75b776e78776d505b1f39c41bb1296c89e27c93047af70308"),
];
const RPM: &str = "/var/tmp/ducky-nvidia-toolkit.rpm";
/// The CDI file, and beside it the toolkit and driver it was written for (Podman reads only
/// `.json` and `.yaml` there).
const CDI: &str = "/etc/cdi/ducky-nvidia.json";
const CDI_STAMP: &str = "/etc/cdi/ducky-nvidia.stamp";
/// The one device a WSL machine's CDI file has: there is no `gpu=0` (`nvcdi/lib-wsl.go`).
const CDI_KIND: &str = "nvidia.com/gpu";
const CDI_DEVICE: &str = "all";

/// Says which piece is there, then what `nvidia-smi` says of the card.
fn look_script() -> String {
    format!(
        "[ -s {CDI} ] && echo \"cdi $(cat {CDI_STAMP} 2>/dev/null)\"; [ -e /dev/dxg ] && echo dxg; s=/usr/lib/wsl/lib/nvidia-smi; \
         [ -x $s ] && echo smi && timeout 15 $s --query-gpu=name,driver_version,memory.total --format=csv,noheader,nounits 2>&1; true"
    )
}

/// `--noscripts`: the package's own scripts would start a service that writes a second CDI file.
fn install_script() -> String {
    let builds: String = TOOLKITS.iter().map(|(processor, url, sha256)| format!("{processor}) u={url}; h={sha256} ;; ")).collect();
    format!(
        "set -e; case \"$(uname -m)\" in {builds}*) echo \"NVIDIA has no toolkit for this processor\" >&2; exit 1 ;; esac; if [ \"$(rpm -q --qf '%{{VERSION}}-%{{RELEASE}}' {TOOLKIT_PACKAGE} 2>/dev/null)\" != {TOOLKIT} ]; then \
         curl -fsSL --proto =https --retry 3 -o {RPM} \"$u\"; \
         echo \"$h  {RPM}\" | sha256sum -c - >/dev/null 2>&1 || {{ echo \"NVIDIA's toolkit {TOOLKIT}: the download is not the pinned build\" >&2; exit 1; }}; \
         rpm -U --oldpackage --noscripts --nosignature {RPM}; rm -f {RPM}; fi"
    )
}

/// Writes the CDI file and prints it as it now stands.
fn cdi_script() -> String {
    format!("set -e; umask 022; mkdir -p /etc/cdi; nvidia-ctk cdi generate --mode=wsl --format=json > {CDI}.part; mv {CDI}.part {CDI}; cat {CDI}")
}

fn stamp_script(stamp: &str) -> String {
    // The driver's version is the machine's word: only plain characters go into a script.
    let plain: String = stamp.chars().filter(|c| c.is_ascii_alphanumeric() || " .-".contains(*c)).collect();
    format!("echo \"{plain}\" > {CDI_STAMP}")
}

fn undo_script() -> String {
    format!("rm -f {CDI} {CDI}.part {CDI_STAMP} {RPM}; rpm -e --noscripts {TOOLKIT_PACKAGE} >/dev/null 2>&1; true")
}

/// Does the CDI file name the device the run flag asks for?
fn check_cdi(text: &str) -> Result<(), String> {
    let spec: Value = serde_json::from_str(text.trim()).map_err(|error| format!("NVIDIA's toolkit wrote an unreadable CDI file: {error}"))?;
    let named = spec["devices"].as_array().into_iter().flatten().any(|device| device["name"] == CDI_DEVICE);
    if spec["kind"] == CDI_KIND && named {
        Ok(())
    } else {
        Err(format!("NVIDIA's toolkit wrote a CDI file without {CDI_KIND}={CDI_DEVICE}"))
    }
}

/// Installs the toolkit and writes the CDI file. A failure takes both away again and answers
/// the step's own error.
fn set_up(machine: &dyn Machine, gpu: &Gpu) -> Result<(), String> {
    let steps = || -> Result<(), String> {
        machine.root(&install_script())?;
        check_cdi(&machine.root(&cdi_script())?)?;
        machine.root(&stamp_script(&gpu.stamp())).map(drop)
    };
    steps().inspect_err(|_| {
        let _ = machine.root(&undo_script());
    })
}

// ── looking for a card ──────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
struct Gpu {
    name: String,
    driver: String,
    memory_mb: u64,
}

impl Gpu {
    fn to_json(&self) -> Value {
        json!({"gpu": self.name, "driver": self.driver, "memory_mb": self.memory_mb})
    }

    fn from_json(saved: &Value) -> Option<Gpu> {
        Some(Gpu { name: saved["gpu"].as_str()?.into(), driver: saved["driver"].as_str()?.into(), memory_mb: saved["memory_mb"].as_u64()? })
    }

    /// What a CDI file is written for: a new driver has its files in another folder.
    fn stamp(&self) -> String {
        format!("{TOOLKIT} {}", self.driver)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Look {
    /// `ready`: the machine's CDI file is there and written for this toolkit and driver.
    Found { gpu: Gpu, ready: bool },
    Asleep,
    None { code: &'static str, why: String, fix: Option<&'static str> },
}

fn none(code: &'static str, why: impl Into<String>, fix: Option<&'static str>) -> Look {
    Look::None { code, why: why.into(), fix }
}

/// What [`look_script`] said, read.
fn read_look(said: &str) -> Look {
    let mut lines = said.lines().map(str::trim).filter(|line| !line.is_empty()).peekable();
    let stamp = lines.next_if(|line| line.starts_with("cdi")).map(|line| line.trim_start_matches("cdi").trim());
    if lines.next_if_eq(&"dxg").is_none() {
        return none("unsupported", NO_DXG, Some(NO_DXG_FIX));
    }
    if lines.next_if_eq(&"smi").is_none() {
        return none("unsupported", NO_NVIDIA, Some(NO_NVIDIA_FIX));
    }
    let rest: Vec<&str> = lines.collect();
    // ponytail: with several cards the first one is named; a container sees them all.
    let card = rest.iter().find_map(|line| {
        let mut parts = line.rsplitn(3, ',').map(str::trim);
        let memory_mb: u64 = parts.next()?.parse().ok()?;
        let driver = parts.next()?.to_string();
        let name = parts.next().filter(|name| !name.is_empty())?.to_string();
        Some(Gpu { name, driver, memory_mb })
    });
    match card {
        Some(gpu) => Look::Found { ready: stamp == Some(gpu.stamp().as_str()), gpu },
        None => none("unsupported", format!("The NVIDIA driver did not answer: {}", rest.first().unwrap_or(&"it said nothing")), Some(NO_NVIDIA_FIX)),
    }
}

/// `ask` runs [`look_script`]; it is called only on Windows with a machine that is already up.
fn look_with(os: Os, state: impl FnOnce() -> Option<EngineState>, ask: impl FnOnce() -> Result<String, String>) -> Look {
    match os {
        Os::Linux => return none("unsupported", ON_LINUX, None),
        Os::MacOs => return none("unsupported", ON_MAC, None),
        Os::Windows => {}
    }
    match state() {
        Some(EngineState::Ready) => match ask() {
            Ok(said) => read_look(&said),
            Err(why) => none("unknown", format!("Ducky couldn't look for a GPU: {why}"), Some("Try again.")),
        },
        Some(EngineState::Sleeping | EngineState::Stopping) => Look::Asleep,
        Some(EngineState::Starting) => none("busy", "Ducky's Linux VM is still starting.", Some("Look again in a moment.")),
        None | Some(EngineState::Absent) => none("disconnected", NO_VM, Some("Set up the Linux VM in the Sandbox tab.")),
        Some(EngineState::Stale) => none("disconnected", "Ducky's Linux VM needs an update first.", Some("Update it in the Sandbox tab.")),
        Some(EngineState::Refused { reason, .. }) => none("disconnected", reason, Some("Open the Sandbox tab's Linux setup.")),
    }
}

/// Ducky's own machine, never one of the person's distros; a fake in tests.
trait Machine {
    /// Never wakes it.
    fn look(&self) -> Look;
    fn wake(&self) -> Result<(), String>;
    /// A script as root in the machine; its stdout, or the last line of its error.
    fn root(&self, script: &str) -> Result<String, String>;
    /// `podman ps` of a machine that is up, as JSON. Never wakes it.
    fn running(&self, chat: &str) -> Result<String, String>;
}

/// The machine of the chat that asks: its containers get the GPU from the CDI file in there.
struct Ducky(vm::Machine);

/// `podman machine ssh` refuses a stopped machine, so one that falls asleep stays asleep.
fn ssh(which: &vm::Machine, root: bool, script: &str, limit: Duration) -> Result<String, String> {
    let paths = engine::Paths::of(which);
    let machine = engine::machine_for(Os::Windows, &paths);
    let mut podman = engine::podman(Os::Windows, &paths, &machine);
    // `podman machine …` calls take no connection (`windows::call_env`).
    podman.env.retain(|(name, _)| name != "CONTAINER_CONNECTION");
    let ran = engine::run_limited(podman.command(&vm::cluster::podman_ssh_args(&machine, root, script)), limit).map_err(|error| error.to_string())?;
    if ran.ok {
        return Ok(ran.stdout);
    }
    // podman's own "exit status 1" line comes after what the script said.
    let said: Vec<&str> = ran.stderr.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let why = said.iter().rfind(|line| !line.contains("exit status")).or(said.last()).copied();
    Err(why.unwrap_or("the machine did not answer").to_string())
}

impl Machine for Ducky {
    fn look(&self) -> Look {
        // A chat's own machine that isn't made yet is made when it wakes: no reason to refuse.
        let state = || match vm::production_of(&self.0).map(|engine| engine.state()) {
            Some(EngineState::Absent) if self.0 != vm::Machine::Shared => Some(EngineState::Sleeping),
            state => state,
        };
        look_with(Os::current(), state, || ssh(&self.0, false, &look_script(), LOOK_LIMIT))
    }

    fn wake(&self) -> Result<(), String> {
        vm::production_of(&self.0).ok_or_else(|| NO_VM.to_string())?.wake().map_err(|error| error.to_string())
    }

    fn root(&self, script: &str) -> Result<String, String> {
        // The idle stop waits for the install.
        let engine = vm::production_of(&self.0);
        let _hold = engine.as_ref().and_then(|engine| engine.hold());
        ssh(&self.0, true, script, SET_UP_LIMIT)
    }

    fn running(&self, chat: &str) -> Result<String, String> {
        let args = ["ps", "--format", "json", "--filter", &format!("label={}={chat}", vm::guest::CHAT_LABEL)].map(String::from);
        vm::podman_quiet_output(&self.0, &args).map(|out| String::from_utf8_lossy(&out).into_owned())
    }
}

// ── what the person allowed ─────────────────────────────────────────────────

/// `{"allowed": {"<chat>": <unix seconds of the yes>}, "last": <the card>}`, in the folder the
/// walls deny to every sandbox.
fn file() -> PathBuf {
    crate::app_data_dir().join("sandbox-gpu.json")
}

/// One change at a time: two clicks never install twice.
static CLICK: Mutex<()> = Mutex::new(());

/// A missing or damaged file is no yes, so damage never opens anything.
fn read(path: &Path) -> Value {
    std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

/// Replace `path`: a temp file beside it, then a rename. Nothing changed: nothing written.
fn save(path: &Path, before: &Value, after: &Value) -> Result<(), String> {
    if before == after {
        return Ok(());
    }
    let failed = |error: std::io::Error| format!("The GPU choice could not be saved: {error}");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    let part = path.with_extension("json.tmp");
    std::fs::write(&part, after.to_string()).and_then(|()| std::fs::rename(&part, path)).map_err(failed)
}

/// When the person said yes for `chat`; None = never.
fn allowed_since(path: &Path, chat: &str) -> Option<u64> {
    if chat.is_empty() {
        return None;
    }
    read(path)["allowed"].get(chat).and_then(Value::as_u64)
}

fn allow(path: &Path, chat: &str, since: Option<u64>) -> Result<(), String> {
    let before = read(path);
    let mut allowed = before["allowed"].as_object().cloned().unwrap_or_default();
    match since {
        Some(at) => allowed.insert(chat.to_string(), json!(at)),
        None => allowed.remove(chat),
    };
    let mut after = before.clone();
    after["allowed"] = Value::Object(allowed);
    save(path, &before, &after)
}

/// Keeps the card for the answers of a sleeping machine; a look that found none forgets it.
fn remember(path: &Path, seen: &Look) {
    let last = match seen {
        Look::Found { gpu, .. } => gpu.to_json(),
        Look::None { code: "unsupported", .. } => Value::Null,
        _ => return,
    };
    let before = read(path);
    if before["last"] != last {
        let mut after = before.clone();
        after["last"] = last;
        // Only what a sleeping machine is answered with: a failed save costs nothing else.
        let _ = save(path, &before, &after);
    }
}

// ── the tab ─────────────────────────────────────────────────────────────────

/// The running containers of `ps` that were made with the GPU: those made since the yes. The
/// chat's own Linux box is none (it has an image label and never gets run flags).
fn made_since(ps: &str, since: u64) -> Vec<String> {
    let rows: Vec<Value> = serde_json::from_str(ps.trim()).unwrap_or_default();
    rows.iter()
        .filter(|row| row["Labels"]["ducky.image"].is_null() && row["Created"].as_u64().is_none_or(|made| made >= since))
        .filter_map(|row| row["Names"][0].as_str().map(String::from))
        .collect()
}

/// The answer for `seen`: the card and the saved choice, or why there is none.
fn shown(path: &Path, chat: &str, seen: Look) -> Value {
    let allowed = allowed_since(path, chat).is_some();
    let mut out = match seen {
        Look::Found { gpu, ready } => {
            let mut out = gpu.to_json();
            out["state"] = json!("ready");
            // A new driver, or a machine made again: containers can't start with the GPU now.
            out["set_up_again"] = json!(allowed && !ready);
            out
        }
        Look::Asleep => {
            let mut out = Gpu::from_json(&read(path)["last"]).map_or_else(|| json!({"gpu": null}), |gpu| gpu.to_json());
            out["state"] = json!("asleep");
            out["note"] = json!(ASLEEP);
            out
        }
        // The card still offers Turn off for a project allowed before the GPU went.
        Look::None { code, why, fix } => {
            let mut no = refusal(code, why, fix);
            no["allowed"] = json!(allowed);
            return no;
        }
    };
    out["ok"] = json!(true);
    out["allowed"] = json!(allowed);
    out
}

fn turn_on(path: &Path, chat: &str, machine: &dyn Machine, now: u64) -> Value {
    let mut seen = machine.look();
    // Looking never wakes the machine; the person's yes may.
    if seen == Look::Asleep {
        if let Err(why) = machine.wake() {
            return refusal("disconnected", format!("Ducky's Linux VM did not start: {why}"), Some("Start it in the Sandbox tab, then turn this on again."));
        }
        seen = machine.look();
    }
    remember(path, &seen);
    if let Look::Found { gpu, ready } = &mut seen {
        if !*ready {
            if let Err(why) = set_up(machine, gpu) {
                return refusal("unknown", format!("NVIDIA's container toolkit could not be set up: {why}. Nothing was turned on."), Some("Check the internet connection, then try again."));
            }
            *ready = true;
        }
        // A second yes keeps the first one's time: the containers made since then have the GPU.
        if let Err(why) = allow(path, chat, Some(allowed_since(path, chat).unwrap_or(now))) {
            return refusal("unknown", why, None);
        }
    }
    shown(path, chat, seen)
}

/// Needs no look: it works with the card gone and the machine asleep.
fn turn_off(path: &Path, chat: &str, machine: &dyn Machine) -> Value {
    let since = allowed_since(path, chat);
    if let Err(why) = allow(path, chat, None) {
        return refusal("unknown", why, None);
    }
    // A machine that is not up runs nothing.
    let restart = since.and_then(|since| machine.running(chat).ok().map(|ps| made_since(&ps, since))).unwrap_or_default();
    let mut out = json!({"ok": true, "allowed": false, "restart": restart});
    if !restart.is_empty() {
        out["note"] = json!(format!("Still using the GPU until you make them again: {}.", restart.join(", ")));
    }
    out
}

/// Whose yes counts: the chat's own. Ducky's models belong to no chat, so theirs is kept under
/// their project's name; no other project gets one without a chat.
fn key_of<'a>(chat: &'a str, project: &'a str) -> &'a str {
    if chat.is_empty() && project == super::models::GPU_PROJECT { project } else { chat }
}

/// `sandbox_gpu(action, chat_id, project)`: `look` (or no action), `on`, `off`.
fn answer(path: &Path, args: &Fields, machine: &dyn Machine, now: u64) -> Value {
    let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
    let (action, chat) = (said("action"), key_of(said("chat_id"), said("project")));
    if !matches!(action, "" | "look" | "on" | "off") {
        return refusal("invalid", format!("'{action}' is not look, on or off; nothing was changed."), None);
    }
    if chat.is_empty() {
        return refusal("invalid", "Name the project's chat (chat_id); nothing was changed.".into(), None);
    }
    let _one = CLICK.lock().unwrap_or_else(PoisonError::into_inner);
    match action {
        "on" => turn_on(path, chat, machine, now),
        "off" => turn_off(path, chat, machine),
        _ => {
            let seen = machine.look();
            remember(path, &seen);
            shown(path, chat, seen)
        }
    }
}

/// The tab's calls: the person's own clicks.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    if let Some(off) = super::platform_notice::later_here("gpu") {
        return off;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs());
    // Podman and the saved choice block: off the async threads.
    let work = move || {
        let said = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim();
        let machine = Ducky(vm::machine_of(key_of(said("chat_id"), said("project"))));
        answer(&file(), &args, &machine, now)
    };
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// An agent's call: never a switch and never an Allow card, so "Allow everything" can't answer it.
pub async fn agent(_args: Value, _who: Value) -> Value {
    refusal("forbidden", ONLY_YOU.into(), Some(WHERE))
}

// ── the run ─────────────────────────────────────────────────────────────────

fn flags_at(os: Os, path: &Path, chat: &str) -> Vec<String> {
    if os == Os::Windows && allowed_since(path, chat).is_some() {
        vec!["--device".into(), format!("{CDI_KIND}={CDI_DEVICE}")]
    } else {
        Vec::new()
    }
}

/// The run flags the person allowed for this project; empty = nothing allowed. The only place
/// that hands out a GPU. Reads one small file: call from sync code.
pub fn flags(chat: &str, project: &str) -> Result<Vec<String>, String> {
    Ok(flags_at(Os::current(), &file(), key_of(chat, project)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn duckys_models_have_a_yes_of_their_own() {
        assert_eq!(key_of("", crate::sandbox::models::GPU_PROJECT), "ducky-models");
        assert_eq!(key_of("chat-1", crate::sandbox::models::GPU_PROJECT), "chat-1", "a chat can't ask in their name");
        assert_eq!(key_of("", "shop"), "", "no other project gets one without a chat");
    }

    const CARD: &str = "dxg\nsmi\nNVIDIA RTX 4070, 566.36, 12282\n";
    const SPEC: &str = r#"{"cdiVersion": "0.5.0", "kind": "nvidia.com/gpu", "devices": [{"name": "all", "containerEdits": {}}]}"#;
    const NOW: u64 = 1_000;

    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!("ducky-gpu-{}", crate::api::uuid4())).join("sandbox-gpu.json")
    }

    /// A machine that keeps what the scripts would leave in it.
    struct Fake {
        card: &'static str,
        asleep: Cell<bool>,
        wakes: Cell<u32>,
        installs: Cell<u32>,
        cdi: RefCell<Option<String>>,
        stamp: RefCell<String>,
        /// The step that fails: "install", "cdi", "spec" (a file without the device) or "stamp".
        fails: Cell<&'static str>,
        ps: &'static str,
    }

    fn fake() -> Fake {
        Fake {
            card: CARD,
            asleep: Cell::new(false),
            wakes: Cell::new(0),
            installs: Cell::new(0),
            cdi: RefCell::new(None),
            stamp: RefCell::default(),
            fails: Cell::new(""),
            ps: "[]",
        }
    }

    impl Machine for Fake {
        fn look(&self) -> Look {
            let state = if self.asleep.get() { EngineState::Sleeping } else { EngineState::Ready };
            look_with(Os::Windows, || Some(state), || {
                let cdi = self.cdi.borrow().as_ref().map(|_| format!("cdi {}\n", self.stamp.borrow())).unwrap_or_default();
                Ok(format!("{cdi}{}", self.card))
            })
        }
        fn wake(&self) -> Result<(), String> {
            self.wakes.set(self.wakes.get() + 1);
            self.asleep.set(false);
            Ok(())
        }
        fn root(&self, script: &str) -> Result<String, String> {
            let step = [(install_script(), "install"), (cdi_script(), "cdi"), (undo_script(), "undo")].into_iter().find(|(known, _)| known == script).map_or("stamp", |(_, step)| step);
            if self.fails.get() == step {
                return Err(format!("{step} went wrong"));
            }
            match step {
                "install" => self.installs.set(self.installs.get() + 1),
                "cdi" => {
                    let text = if self.fails.get() == "spec" { SPEC.replace("all", "none") } else { SPEC.to_string() };
                    *self.cdi.borrow_mut() = Some(text.clone());
                    return Ok(text);
                }
                "undo" => {
                    *self.cdi.borrow_mut() = None;
                    self.stamp.borrow_mut().clear();
                }
                _ => *self.stamp.borrow_mut() = script.split('"').nth(1).unwrap().to_string(),
            }
            Ok(String::new())
        }
        fn running(&self, _chat: &str) -> Result<String, String> {
            Ok(self.ps.to_string())
        }
    }

    fn ask(path: &Path, machine: &Fake, action: &str, chat: &str) -> Value {
        answer(path, json!({"action": action, "chat_id": chat}).as_object().unwrap(), machine, NOW)
    }

    fn windows(state: Option<EngineState>, said: &str) -> Look {
        look_with(Os::Windows, || state, || Ok(said.to_string()))
    }

    #[test]
    fn a_card_answers_its_name_driver_and_memory() {
        let out = ask(&scratch(), &fake(), "look", "shop");
        assert_eq!(out, json!({"ok": true, "state": "ready", "gpu": "NVIDIA RTX 4070", "driver": "566.36", "memory_mb": 12282, "allowed": false, "set_up_again": false}));
    }

    #[test]
    fn each_missing_piece_has_its_own_sentence() {
        let looks = [
            windows(None, CARD),
            windows(Some(EngineState::Stale), CARD),
            windows(Some(EngineState::Starting), CARD),
            windows(Some(EngineState::Ready), ""),
            windows(Some(EngineState::Ready), "dxg\n"),
            windows(Some(EngineState::Ready), "dxg\nsmi\nNVIDIA-SMI has failed because it couldn't communicate with the driver.\n"),
            look_with(Os::Windows, || Some(EngineState::Ready), || Err("ssh ended".into())),
        ];
        let said: Vec<String> = looks
            .into_iter()
            .map(|look| match look {
                Look::None { why, .. } => why,
                other => panic!("a missing piece read as {other:?}"),
            })
            .collect();
        let different: std::collections::HashSet<&String> = said.iter().collect();
        assert_eq!(different.len(), said.len(), "{said:?}");
        assert!(said[5].contains("couldn't communicate"), "the driver's own words are kept: {}", said[5]);
    }

    #[test]
    fn linux_says_why() {
        let look = look_with(Os::Linux, || panic!("the engine is not asked"), || panic!("the machine is not asked"));
        let out = shown(&scratch(), "shop", look);
        assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("unsupported")));
        assert!(out["error"].as_str().is_some_and(|why| why.contains("virtual machine") && why.contains("no GPU")), "{out}");
    }

    #[test]
    fn a_mac_says_why_and_not_that_it_comes() {
        let look = look_with(Os::MacOs, || panic!("the engine is not asked"), || panic!("the machine is not asked"));
        let out = shown(&scratch(), "shop", look);
        assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("unsupported")));
        let why = out["error"].as_str().unwrap();
        assert!(why.contains("virtual machine") && !why.contains("yet") && !why.contains("later"), "{why}");
    }

    #[test]
    fn a_look_never_wakes_the_machine() {
        let (path, machine) = (scratch(), fake());
        machine.asleep.set(true);
        let out = ask(&path, &machine, "look", "shop");
        assert_eq!((&out["state"], &out["gpu"]), (&json!("asleep"), &Value::Null));
        machine.asleep.set(false);
        ask(&path, &machine, "look", "shop");
        machine.asleep.set(true);
        assert_eq!(ask(&path, &machine, "look", "shop")["gpu"], "NVIDIA RTX 4070", "the card it had when it ran");
        assert_eq!(machine.wakes.get(), 0);
        // The person's yes may.
        assert_eq!(ask(&path, &machine, "on", "shop")["allowed"], true);
        assert_eq!(machine.wakes.get(), 1);
    }

    #[test]
    fn a_failed_setup_leaves_no_cdi_file() {
        for step in ["install", "cdi", "spec", "stamp"] {
            let (path, machine) = (scratch(), fake());
            machine.fails.set(step);
            let out = ask(&path, &machine, "on", "shop");
            assert_eq!(out["ok"], false, "{step}");
            let why = out["error"].as_str().unwrap();
            assert!(why.contains(if step == "spec" { "without nvidia.com/gpu=all" } else { step }), "the real error: {why}");
            assert!(machine.cdi.borrow().is_none(), "{step}: the CDI file stayed");
            assert!(flags_at(Os::Windows, &path, "shop").is_empty(), "{step}: nothing was turned on");
        }
    }

    #[test]
    fn setup_runs_once() {
        let (path, machine) = (scratch(), fake());
        for chat in ["shop", "shop", "blog"] {
            assert_eq!(ask(&path, &machine, "on", chat)["allowed"], true);
        }
        assert_eq!(machine.installs.get(), 1);
        assert_eq!(*machine.stamp.borrow(), "1.20.0-1 566.36");
        assert_eq!(ask(&path, &machine, "look", "shop")["set_up_again"], false);
    }

    #[test]
    fn a_new_driver_asks_for_the_setup_again() {
        let (path, mut machine) = (scratch(), fake());
        ask(&path, &machine, "on", "shop");
        machine.card = "dxg\nsmi\nNVIDIA RTX 4070, 570.10, 12282\n";
        assert_eq!(ask(&path, &machine, "look", "shop")["set_up_again"], true);
        assert_eq!(ask(&path, &machine, "look", "blog")["set_up_again"], false, "a project without the GPU needs nothing");
        assert_eq!(ask(&path, &machine, "on", "shop")["set_up_again"], false);
        assert_eq!(*machine.stamp.borrow(), "1.20.0-1 570.10");
    }

    #[test]
    fn the_pinned_download_is_checked_before_it_is_installed() {
        let script = install_script();
        for (processor, url, sha256) in TOOLKITS {
            assert!(url.starts_with("https://") && url.ends_with(&format!("/{processor}/{TOOLKIT_PACKAGE}-{TOOLKIT}.{processor}.rpm")), "{url}");
            assert!(sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()), "{processor}");
            assert!(script.contains(&format!("{processor}) u={url}; h={sha256} ;;")), "{script}");
        }
        assert_ne!(TOOLKITS[0].2, TOOLKITS[1].2);
        let (check, install) = (script.find("sha256sum -c").unwrap(), script.find("rpm -U").unwrap());
        assert!(check < install, "{script}");
        assert!(!stamp_script("1 $(reboot)\"; x").contains("$("), "nothing the machine says runs as a script");
    }

    #[test]
    fn a_project_without_a_yes_gets_no_flag() {
        let (path, machine) = (scratch(), fake());
        assert!(flags_at(Os::Windows, &path, "shop").is_empty(), "off until turned on");
        ask(&path, &machine, "on", "shop");
        assert_eq!(flags_at(Os::Windows, &path, "shop"), ["--device", "nvidia.com/gpu=all"]);
        assert!(flags_at(Os::Windows, &path, "blog").is_empty() && flags_at(Os::Windows, &path, "").is_empty());
        assert!(flags_at(Os::Linux, &path, "shop").is_empty() && flags_at(Os::MacOs, &path, "shop").is_empty(), "no GPU outside Windows");
        ask(&path, &machine, "off", "shop");
        assert!(flags_at(Os::Windows, &path, "shop").is_empty());
        // A damaged file brings none.
        std::fs::write(&path, "{\"allowed\": {\"shop\": 1").unwrap();
        assert!(flags_at(Os::Windows, &path, "shop").is_empty());
    }

    #[test]
    fn nothing_is_turned_on_without_a_card_or_a_chat() {
        let (path, mut machine) = (scratch(), fake());
        assert_eq!(ask(&path, &machine, "on", "")["code"], "invalid");
        assert_eq!(ask(&path, &machine, "always", "shop")["code"], "invalid");
        machine.card = "";
        assert_eq!(ask(&path, &machine, "on", "shop")["ok"], false);
        assert_eq!(machine.installs.get(), 0);
        assert!(allowed_since(&path, "shop").is_none());
    }

    #[test]
    fn taking_it_back_names_the_containers_that_still_have_it() {
        let (path, mut machine) = (scratch(), fake());
        machine.ps = r#"[{"Names": ["ducky-shop-web"], "Created": 1500, "Labels": {"ducky.chat": "shop"}},
            {"Names": ["ducky-shop-db"], "Created": 900, "Labels": {"ducky.chat": "shop"}},
            {"Names": ["ducky-shop"], "Created": 1600, "Labels": {"ducky.chat": "shop", "ducky.image": "ducky-box:1"}}]"#;
        ask(&path, &machine, "on", "shop");
        let out = ask(&path, &machine, "off", "shop");
        assert_eq!(out["restart"], json!(["ducky-shop-web"]), "made after the yes; the others never had the GPU");
        assert!(out["note"].as_str().unwrap().contains("ducky-shop-web"));
        assert_eq!(ask(&path, &machine, "off", "shop")["restart"], json!([]), "it was off already");
    }

    #[tokio::test]
    async fn an_agent_cannot_allow_a_gpu() {
        let out = agent(json!({"action": "on", "chat_id": "agents-own-chat"}), json!({"conv_id": "agents-own-chat"})).await;
        assert_eq!((&out["ok"], &out["code"]), (&json!(false), &json!("forbidden")));
        assert!(out["fix"].as_str().unwrap().contains("Sandbox tab"), "says where to click");
        assert!(flags("agents-own-chat", "").unwrap().is_empty());
        assert!(!file().starts_with(crate::sandbox::paths::root()), "no walled program can write the choice");
    }
}
