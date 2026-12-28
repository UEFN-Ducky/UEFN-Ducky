//! WSL pieces of Ducky's Podman machine on Windows (S6.2): the pinned Podman builds, the
//! WSL 2 check (S8.5's reason when it is missing) and the one-folder drvfs mount that
//! replaces the machine's automount of every drive (S1.3 step 6).

use std::path::Path;
use std::time::{Duration, Instant};

use super::runtimes::{Arch, Kind, Manifest, Os};

pub const PODMAN_VERSION: &str = "6.2.1";

/// Podman's remote client for Windows (S1.3: checked 2026-12-13). `machine` drives WSL.
pub const MANIFESTS: [Manifest; 2] = [
    Manifest {
        name: "podman",
        version: PODMAN_VERSION,
        os: Os::Windows,
        arch: Arch::X64,
        kind: Kind::Zip,
        url: "https://github.com/podman-container-tools/podman/releases/download/v6.2.1/podman-remote-release-windows_amd64.zip",
        sha256: "a42468966997bade4e161b8a5aac96f757f4f88e5d5aa8a4ccaa4e3c089bd55d",
        folder: "podman-6.2.1",
        strip: "podman-6.2.1",
        check: "usr/bin/podman.exe",
    },
    Manifest {
        name: "podman",
        version: PODMAN_VERSION,
        os: Os::Windows,
        arch: Arch::Arm64,
        kind: Kind::Zip,
        url: "https://github.com/podman-container-tools/podman/releases/download/v6.2.1/podman-remote-release-windows_arm64.zip",
        sha256: "56fc19da947fbc62deaaf55ff09acb8607c017ee068f2cee879122a5d02bd15d",
        folder: "podman-6.2.1",
        strip: "podman-6.2.1",
        check: "usr/bin/podman.exe",
    },
];

/// What this PC's WSL can do (S8.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WslState {
    Ready,
    NotInstalled,
    NoVirtualization,
    /// The inbox WSL (no `--status`/`--version`) or WSL 1 as the default.
    Old,
    /// WSL is there and gave no clear answer (busy, its service failed): nothing is known.
    NoAnswer,
}

impl WslState {
    /// S8.5's reasons, word for word. The badge matches the whole word `WSL`.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            WslState::Ready => None,
            WslState::NotInstalled => Some("This PC needs WSL for sandboxes. Press Turn on WSL (it asks for admin, then a restart)."),
            WslState::NoVirtualization => Some("Turn on virtualization in the PC's BIOS, or move to Windows 11."),
            WslState::Old => Some("Update WSL: run wsl --update."),
            WslState::NoAnswer => Some("WSL is not answering right now. Try again shortly."),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WslState::Ready => "ready",
            WslState::NotInstalled => "not_installed",
            WslState::NoVirtualization => "no_virtualization",
            WslState::Old => "old",
            WslState::NoAnswer => "no_answer",
        }
    }
}

/// What a failed `wsl --status` clearly says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NotInstalled,
    /// WSL is there and names an error.
    Error,
}

/// The clear word in a failed `wsl --status`, in every language; None: ask again. Without WSL
/// the answer names the way to install it (`wsl.exe --install`, aka.ms/wslinstall). A WSL
/// without a distro says `--install <Distro>`: that one is installed.
pub(crate) fn refusal(said: &str) -> Option<Refusal> {
    let text = said.to_lowercase();
    if text.contains("aka.ms/wslinstall") || text.contains("wsl_optional_component_required") {
        return Some(Refusal::NotInstalled);
    }
    // `Error code: Wsl/Service/0x…`; not the `/wsl/` of a link.
    if text.replace("/wsl/", "").contains("wsl/") || text.contains("0x8") {
        return Some(Refusal::Error);
    }
    (text.contains("--install") && !text.contains("--install <")).then_some(Refusal::NotInstalled)
}

/// How often an unclear `wsl --status` is asked, how long after each, and how long after the
/// first ask no other one begins.
const ASKS: u32 = 3;
pub(crate) const ASK_AGAIN: Duration = Duration::from_secs(2);
const ASKS_WITHIN: Duration = Duration::from_secs(30);

/// The unclear answers to one question so far. One alone says nothing: WSL failed with words
/// nobody knew a second before it answered well.
pub(crate) struct Unclear {
    began: Instant,
    asked: u32,
    with_words: u32,
}

/// What to do after an unclear answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Ask,
    /// The same every time: a WSL too old for `--status`, or none.
    Missing,
    NoAnswer,
}

impl Unclear {
    pub(crate) fn new() -> Unclear {
        Unclear { began: Instant::now(), asked: 0, with_words: 0 }
    }

    /// One more unclear answer. The log keeps its words.
    pub(crate) fn heard(&mut self, said: &str, code: Option<i32>) -> Next {
        self.asked += 1;
        self.with_words += u32::from(!said.trim().is_empty());
        tracing::warn!(target: "sandbox_vm", ask = self.asked, ?code, said = %for_the_log(said), "wsl --status gave an unclear answer");
        if self.asked >= ASKS {
            if self.with_words == self.asked { Next::Missing } else { Next::NoAnswer }
        } else if self.began.elapsed() >= ASKS_WITHIN {
            Next::NoAnswer
        } else {
            Next::Ask
        }
    }
}

/// WSL's words without a path or a distro's name: a line ends at its first quote, path or
/// colon, and after a colon only an error code or an option stays.
fn for_the_log(said: &str) -> String {
    let line = |line: &str| -> String {
        let mut before = ' ';
        for (at, c) in line.char_indices() {
            let opens = (before.is_whitespace() || before == '(') && matches!(c, '\'' | '/' | '~');
            if matches!(c, ':' | '：') {
                let value = line[at + c.len_utf8()..].split_whitespace().next().unwrap_or_default();
                let lower = value.to_lowercase();
                let known = ["wsl/", "0x", "--"].iter().any(|start| lower.starts_with(start)) && !value.contains('\\');
                return format!("{}: {}", &line[..at], if known { value } else { "(left out)" });
            }
            if opens || matches!(c, '\\' | '"' | '“' | '„' | '«' | '‘' | '‚' | '「') {
                return format!("{}(left out)", &line[..at]);
            }
            before = c;
        }
        line.into()
    };
    let all: Vec<String> = said.lines().map(|l| line(l.trim())).filter(|l| !l.is_empty()).collect();
    all.join(" | ").chars().take(400).collect()
}

/// Read `wsl --status` + `wsl --version` output (joined) and `--status`'s exit code. None: an
/// unclear answer ([`Unclear`]).
pub fn state_from(output: &str, exit_code: Option<i32>) -> Option<WslState> {
    let text = output.to_lowercase();
    if ["virtual machine platform", "virtualization", "hcs_e_hyperv_not_installed", "0x80370102"].iter().any(|said| text.contains(said)) {
        return Some(WslState::NoVirtualization);
    }
    if exit_code.is_some() && (text.contains("invalid command line option") || text.contains("default version: 1")) {
        return Some(WslState::Old);
    }
    if exit_code == Some(0) {
        return Some(WslState::Ready);
    }
    refusal(output).map(|refusal| match refusal {
        Refusal::NotInstalled => WslState::NotInstalled,
        Refusal::Error => WslState::NoAnswer,
    })
}

/// wsl.exe speaks UTF-16LE unless `WSL_UTF8=1` took; read either.
fn decode(bytes: &[u8]) -> String {
    let odd_nuls = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
    if bytes.len() >= 2 && odd_nuls * 2 >= bytes.len() / 2 {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

pub(crate) fn wsl_exe() -> std::path::PathBuf {
    std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into()).join("System32").join("wsl.exe")
}

/// Runs `wsl <args>`: (stdout + stderr, exit code), None when it did not run.
async fn wsl_says(args: &[&str]) -> Option<(String, Option<i32>)> {
    let mut command = tokio::process::Command::new(wsl_exe());
    command
        .args(args)
        .env("WSL_UTF8", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    match tokio::time::timeout(Duration::from_secs(30), command.output()).await {
        Ok(Ok(out)) => Some((format!("{}\n{}", decode(&out.stdout), decode(&out.stderr)), out.status.code())),
        _ => None,
    }
}

/// This PC's WSL. Off Windows, and where wsl.exe is missing, `NotInstalled`.
#[allow(clippy::disallowed_methods)] // a stat
pub async fn state() -> WslState {
    if !cfg!(windows) {
        return WslState::NotInstalled;
    }
    let ask = || async {
        let (status, code) = wsl_says(&["--status"]).await?;
        let version = match code {
            Some(0) => wsl_says(&["--version"]).await.map(|(said, _)| said).unwrap_or_default(),
            _ => String::new(),
        };
        Some((format!("{status}\n{version}"), code))
    };
    state_asked(ask, wsl_exe().is_file(), ASK_AGAIN).await
}

/// [`state`] from what `ask` hears (None: no answer in time, or it did not start). `there`:
/// wsl.exe is on this PC.
async fn state_asked<A: std::future::Future<Output = Option<(String, Option<i32>)>>>(ask: impl Fn() -> A, there: bool, pause: Duration) -> WslState {
    let mut unclear = Unclear::new();
    loop {
        let Some((said, code)) = ask().await else {
            return if there { WslState::NoAnswer } else { WslState::NotInstalled };
        };
        if let Some(state) = state_from(&said, code) {
            return state;
        }
        match unclear.heard(&said, code) {
            Next::Ask => tokio::time::sleep(pause).await,
            Next::Missing => return WslState::NotInstalled,
            Next::NoAnswer => return WslState::NoAnswer,
        }
    }
}

/// Names of the running WSL distros (read only: Ducky never stops one).
pub async fn running_distros() -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    match wsl_says(&["--list", "--running", "--quiet"]).await {
        Some((said, Some(0))) => distro_names(&said),
        _ => Vec::new(),
    }
}

pub(crate) fn distro_names(said: &str) -> Vec<String> {
    said.lines().map(|line| line.trim().trim_matches('\u{feff}')).filter(|line| !line.is_empty()).map(String::from).collect()
}

/// Refuse before any download or `machine init` unless WSL is ready.
pub fn gate(state: WslState) -> Result<(), String> {
    gate_with(state, super::check::why_no_vm)
}

/// The BIOS is one of four reasons for no virtualization: Windows' own answer (`why`, asked for
/// that state only) comes before the general sentence.
fn gate_with(state: WslState, why: impl FnOnce() -> Option<(String, String)>) -> Result<(), String> {
    let Some(reason) = state.reason() else { return Ok(()) };
    match if state == WslState::NoVirtualization { why() } else { None } {
        Some((why, fix)) => Err(format!("No virtual machine runs on this PC: {why}. {fix}")),
        None => Err(reason.into()),
    }
}

pub const DECLINED: &str = "Windows didn't get permission.";
/// Win32 ERROR_CANCELLED: the person said no to the admin prompt.
const ERROR_CANCELLED: u32 = 1223;

/// The one elevated call `walls_enable_wsl` makes: (verb, program, parameters).
pub fn install_call() -> (&'static str, std::path::PathBuf, &'static str) {
    ("runas", wsl_exe(), "--install --no-distribution")
}

/// The answer for the install's outcome: Ok(exit code) or Err(Win32 error from ShellExecuteEx).
pub fn install_answer(outcome: Result<u32, u32>) -> serde_json::Value {
    use serde_json::json;
    match outcome {
        Ok(0) => json!({"ok": true, "restart_needed": true}),
        Ok(code) => json!({"ok": false, "restart_needed": false, "error": format!("wsl --install stopped with code {code}.")}),
        Err(ERROR_CANCELLED) => json!({"ok": false, "restart_needed": false, "declined": true, "error": DECLINED}),
        Err(code) => json!({"ok": false, "restart_needed": false, "error": format!("Windows could not start wsl --install (error {code}).")}),
    }
}

/// S8.5 `walls_enable_wsl`: Windows shows its own admin prompt (ShellExecuteEx `runas`), then
/// `wsl --install --no-distribution` runs; waits up to 30 min. The person's click only: never
/// an agent tool (`Reach::ThisPc`, not in `tool_contract.json`).
pub async fn enable_wsl() -> serde_json::Value {
    let (verb, program, params) = install_call();
    let outcome = tokio::task::spawn_blocking(move || shell_execute(verb, &program, params, true)).await.unwrap_or(Err(0));
    install_answer(outcome)
}

/// Proof that a call comes from the person's own click on this PC (the panel's
/// `Reach::ThisPc` methods), never from an agent tool. Only [`LocalClick::from_panel`] makes one.
pub struct LocalClick {
    _private: (),
}

pub const NOT_LOCAL: &str = "Only your own click in Ducky on this PC can change WSL.";

impl LocalClick {
    /// `this_pc`: the panel call came over `Reach::ThisPc`.
    pub fn from_panel(this_pc: bool) -> Result<LocalClick, String> {
        if this_pc {
            Ok(LocalClick { _private: () })
        } else {
            Err(NOT_LOCAL.into())
        }
    }
}

/// `major.minor.patch` from `wsl --version`'s first line (`WSL version: 2.5.7.0`).
pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let line = text.lines().find(|line| line.to_lowercase().starts_with("wsl version"))?;
    let mut parts = line.rsplit(':').next()?.trim().split('.').map(|part| part.trim().parse::<u32>());
    Some((parts.next()?.ok()?, parts.next()?.ok()?, parts.next().and_then(Result::ok).unwrap_or(0)))
}

/// This PC's WSL version, or None (not installed, or the inbox WSL without `--version`).
pub async fn version() -> Option<(u32, u32, u32)> {
    if !cfg!(windows) {
        return None;
    }
    match wsl_says(&["--version"]).await {
        Some((said, Some(0))) => parse_version(&said),
        _ => None,
    }
}

/// WSL Settings (`wslsettings.exe`) ships with the Store WSL from 2.3.
pub const SETTINGS_MIN: (u32, u32, u32) = (2, 3, 0);
/// Podman's rootful machine needs this WSL (S1.5).
pub const ROOTFUL_MIN: (u32, u32, u32) = (2, 7, 5);
pub const NOT_WINDOWS: &str = "WSL is only on Windows.";

/// The one call `walls_update_wsl` makes: `wsl.exe --update` (elevated by Windows itself).
/// Without WSL the answer points at Turn on WSL instead.
#[allow(clippy::disallowed_methods)] // a stat
pub fn update_argv(windows: bool, version: Option<(u32, u32, u32)>, _click: &LocalClick) -> Result<(std::path::PathBuf, Vec<String>), String> {
    if !windows {
        return Err(NOT_WINDOWS.into());
    }
    if version.is_none() && !wsl_exe().is_file() {
        return Err(WslState::NotInstalled.reason().unwrap_or_default().into());
    }
    Ok((wsl_exe(), vec!["--update".into()]))
}

/// WSL Settings, where the person sets WSL's own memory and processor ceiling.
#[allow(clippy::disallowed_methods)] // a stat
pub fn settings_exe(windows: bool, version: Option<(u32, u32, u32)>, program_files: &std::path::Path, _click: &LocalClick) -> Result<std::path::PathBuf, String> {
    if !windows {
        return Err(NOT_WINDOWS.into());
    }
    if version.is_none_or(|v| v < SETTINGS_MIN) {
        return Err("WSL Settings needs WSL 2.3 or newer: press Update WSL first.".into());
    }
    let exe = program_files.join("WSL").join("wslsettings").join("wslsettings.exe");
    if !exe.is_file() {
        return Err("WSL Settings isn't on this PC: press Update WSL to get it.".into());
    }
    Ok(exe)
}

/// The answer to an update: like [`install_answer`], and a refused or failed update keeps the
/// machine as it was (`vm_kept`). The new WSL takes over once every distro has stopped; Ducky
/// restarts only its own machine.
pub fn update_answer(outcome: Result<u32, u32>) -> serde_json::Value {
    let mut answer = install_answer(outcome);
    let done = answer["ok"] == true;
    answer["vm_kept"] = serde_json::json!(!done);
    if !done && answer["declined"] == true {
        answer["error"] = serde_json::json!(format!("{DECLINED} The sandbox VM keeps running on the WSL it has."));
    }
    answer
}

/// S8.35 `walls_update_wsl` (the person's click only).
pub async fn update_wsl(click: &LocalClick) -> serde_json::Value {
    let current = version().await;
    let (program, args) = match update_argv(cfg!(windows), current, click) {
        Ok(call) => call,
        Err(error) => return serde_json::json!({"ok": false, "error": error, "vm_kept": true}),
    };
    let params = args.join(" ");
    let outcome = tokio::task::spawn_blocking(move || shell_execute("runas", &program, &params, true)).await.unwrap_or(Err(0));
    update_answer(outcome)
}

/// S8.35 `walls_open_wsl_settings` (the person's click only): opens WSL Settings, no wait.
pub async fn open_settings(click: &LocalClick) -> serde_json::Value {
    let current = version().await;
    let program_files = std::env::var_os("ProgramFiles").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Program Files".into());
    match settings_exe(cfg!(windows), current, &program_files, click) {
        Err(error) => serde_json::json!({"ok": false, "error": error}),
        Ok(exe) => match tokio::task::spawn_blocking(move || shell_execute("open", &exe, "", false)).await.unwrap_or(Err(0)) {
            Ok(_) => serde_json::json!({"ok": true}),
            Err(code) => serde_json::json!({"ok": false, "error": format!("Windows could not open WSL Settings (error {code}).")}),
        },
    }
}

/// What WSL lets the machine use: `.wslconfig`'s `[wsl2] memory`/`processors` when set, else
/// WSL's defaults (half the PC's memory, every thread). `podman machine init --cpus/--memory`
/// do not change it (S1.5), so this is the ceiling the app shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ceiling {
    pub memory_mb: u64,
    pub cpus: u32,
    pub from_wslconfig: bool,
}

fn size_mb(text: &str) -> Option<u64> {
    let text = text.trim().trim_matches('"').to_ascii_lowercase();
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    let number: u64 = digits.parse().ok()?;
    match text[digits.len()..].trim() {
        "gb" | "g" => Some(number * 1024),
        "mb" | "m" => Some(number),
        "tb" | "t" => Some(number * 1024 * 1024),
        "kb" | "k" => Some(number / 1024),
        "" | "b" => Some(number / (1024 * 1024)),
        _ => None,
    }
}

/// Reads `.wslconfig` (never writes it).
pub fn effective_ceiling(pc_memory_mb: u64, pc_threads: u32, wslconfig: Option<&str>) -> Ceiling {
    let mut ceiling = Ceiling { memory_mb: pc_memory_mb / 2, cpus: pc_threads.max(1), from_wslconfig: false };
    let mut in_wsl2 = false;
    for line in wslconfig.unwrap_or_default().lines() {
        let line = line.split(['#', ';']).next().unwrap_or_default().trim();
        if line.starts_with('[') {
            in_wsl2 = line.eq_ignore_ascii_case("[wsl2]");
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| in_wsl2) else { continue };
        match key.trim().to_ascii_lowercase().as_str() {
            "memory" => {
                if let Some(mb) = size_mb(value).filter(|mb| *mb > 0) {
                    ceiling.memory_mb = mb.min(pc_memory_mb);
                    ceiling.from_wslconfig = true;
                }
            }
            "processors" => {
                if let Ok(cpus) = value.trim().parse::<u32>() {
                    ceiling.cpus = cpus.clamp(1, pc_threads.max(1));
                    ceiling.from_wslconfig = true;
                }
            }
            _ => {}
        }
    }
    ceiling
}

/// Each capability the app offers with this WSL: `null` when supported, else why and its fix.
pub fn capabilities(windows: bool, version: Option<(u32, u32, u32)>) -> serde_json::Value {
    let need = |min: (u32, u32, u32), what: &str| -> serde_json::Value {
        if !windows {
            serde_json::json!(NOT_WINDOWS)
        } else if version.is_some_and(|v| v >= min) {
            serde_json::Value::Null
        } else {
            serde_json::json!(format!("{what} needs WSL {}.{}.{} or newer: press Update WSL.", min.0, min.1, min.2))
        }
    };
    serde_json::json!({
        "settings_app": need(SETTINGS_MIN, "WSL Settings"),
        "rootful_machine": need(ROOTFUL_MIN, "A rootful sandbox VM"),
    })
}

/// ShellExecuteEx: `runas` gets Windows' own admin prompt. `wait`: until the program exits
/// (30 min at most) and its exit code; else Ok(0) once started. Err is the Win32 error.
#[cfg(windows)]
fn shell_execute(verb: &str, program: &std::path::Path, params: &str, wait: bool) -> Result<u32, u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let wide = |text: &std::ffi::OsStr| -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        text.encode_wide().chain(Some(0)).collect()
    };
    let (verb, program, params) = (wide(verb.as_ref()), wide(program.as_os_str()), wide(params.as_ref()));
    // SAFETY: plain Win32 calls; the strings outlive them and the handle is closed once.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = program.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = if wait { 0 } else { 1 }; // SW_HIDE for wsl.exe, SW_SHOWNORMAL for an app
        if ShellExecuteExW(&mut info) == 0 {
            return Err(GetLastError());
        }
        if info.hProcess.is_null() {
            return Ok(0);
        }
        let mut code = 0u32;
        if wait {
            WaitForSingleObject(info.hProcess, 30 * 60 * 1000);
            GetExitCodeProcess(info.hProcess, &mut code);
        }
        CloseHandle(info.hProcess);
        Ok(code)
    }
}

#[cfg(not(windows))]
fn shell_execute(_verb: &str, _program: &std::path::Path, _params: &str, _wait: bool) -> Result<u32, u32> {
    Err(50) // ERROR_NOT_SUPPORTED
}

/// `C:\a b\c` as `('c', "/a b/c")`; None for anything but a drive path.
fn drive_path(windows: &Path) -> Option<(char, String)> {
    let text = windows.to_string_lossy();
    let mut chars = text.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    if chars.next() != Some(':') {
        return None;
    }
    let rest = text[2..].replace('\\', "/");
    let rest = rest.trim_end_matches('/');
    if !rest.starts_with('/') || rest.split('/').any(|part| part == "..") {
        return None;
    }
    Some((drive.to_ascii_lowercase(), rest.to_string()))
}

// Where the machine mounts Ducky's folder: never under `/mnt/<drive>/Users/<name>/...`,
// whose folder names would spell the PC's path inside the machine.
use super::vm::paths::MACHINE_ROOT;

/// `windows` as drvfs takes it (`C:\a b\c`); None for anything but a drive path.
fn drvfs_source(windows: &Path) -> Option<String> {
    let (drive, rest) = drive_path(windows)?;
    Some(format!("{}:{}", drive.to_ascii_uppercase(), rest.replace('/', "\\")))
}

/// One POSIX shell word.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Root shell script, once per machine: keep the originals, turn automount off (every other
/// section of `/etc/wsl.conf` stays) and leave no drvfs line in `/etc/fstab`. Takes effect on
/// restart. Ducky's folder is not mounted from fstab: a mount that fails there drops the
/// machine into systemd's maintenance mode, where Podman can't reach it. [`mount_script`]
/// mounts it after each start.
pub const ONE_FOLDER_SCRIPT: &str = "set -e; [ -f /etc/wsl.conf.ducky-orig ] || cp /etc/wsl.conf /etc/wsl.conf.ducky-orig; touch /etc/fstab; \
     [ -f /etc/fstab.ducky-orig ] || cp /etc/fstab /etc/fstab.ducky-orig; \
     awk '/^\\[/{skip=($0==\"[automount]\")} !skip' /etc/wsl.conf.ducky-orig > /etc/wsl.conf; \
     printf '\\n[automount]\\nenabled=false\\nmountFsTab=true\\n' >> /etc/wsl.conf; \
     grep -v ' drvfs ' /etc/fstab.ducky-orig > /etc/fstab || true";

/// The empty file in `windows` whose name says which PC folder [`MACHINE_ROOT`] shows
/// (`.ducky-mount-<8 hex of the drvfs source>`). The machine outlives a Ducky: another data
/// root (a second install, the live tests) found the folder of the first still mounted, and
/// every box mount of its own sandboxes failed `statfs … no such file or directory`.
pub fn mount_marker(windows: &Path) -> Option<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    let source = drvfs_source(windows)?.to_ascii_lowercase();
    let hash: String = Sha256::digest(source.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect();
    Some(windows.join(format!(".ducky-mount-{hash}")))
}

/// [`mount_marker`] as the machine sees it.
fn marker_in_machine(windows: &Path) -> Option<String> {
    let marker = mount_marker(windows)?;
    Some(format!("{MACHINE_ROOT}/{}", marker.file_name()?.to_string_lossy()))
}

/// Root shell script, after every start: mount `windows` (and nothing else of the PC) at
/// [`MACHINE_ROOT`] as the machine's user, then remove the empty folders left under an
/// unmounted `/mnt/<drive>` (automount's mount points, an earlier Ducky's `/mnt/c/Users/...`
/// chain). `-xdev` and `-empty`: never a file, never anything on a mounted drive. WSL's `/`
/// is a private mount; it is made shared first, so a namespace made from now on (rootless
/// Podman's) also gets what is mounted later. A mount that doesn't show `windows`' own
/// [`mount_marker`] is another folder's: it is let go (lazily: a running box keeps its binds)
/// and `windows` is mounted in its place.
pub fn mount_script(windows: &Path) -> Option<String> {
    let marker = quote(&marker_in_machine(windows)?);
    Some(format!(
        "set -e; mount --make-rshared /; mkdir -p {MACHINE_ROOT}; if mountpoint -q {MACHINE_ROOT} && [ ! -e {marker} ]; then umount -l {MACHINE_ROOT}; fi; \
         mountpoint -q {MACHINE_ROOT} || mount -t drvfs -o rw,noatime,uid=1000,gid=1000 {} {MACHINE_ROOT}; \
         for d in /mnt/?; do if [ -d \"$d\" ] && ! mountpoint -q \"$d\"; then find \"$d\" -xdev -depth -type d -empty -delete 2>/dev/null || true; fi; done",
        quote(&drvfs_source(windows)?)
    ))
}

/// Root shell script that puts automount back as it was (the fallback).
pub const RESTORE_SCRIPT: &str =
    "set -e; if [ -f /etc/wsl.conf.ducky-orig ]; then cp /etc/wsl.conf.ducky-orig /etc/wsl.conf; fi; if [ -f /etc/fstab.ducky-orig ]; then cp /etc/fstab.ducky-orig /etc/fstab; fi";

/// User script: rootless Podman keeps a mount namespace of its own, made at boot, before
/// [`mount_script`] ran, and a private `/` passed nothing on to it: containers would bind an
/// empty folder. When that namespace doesn't show the mount of `windows` (its
/// [`mount_marker`]) it is made again (`podman system migrate`) and the engine is stopped
/// (`stop_engine`), so it starts inside the new one.
pub fn share_mount_script(windows: &Path, stop_engine: &str) -> Option<String> {
    let marker = quote(&marker_in_machine(windows)?);
    Some(format!("podman unshare sh -c {} 2>/dev/null || {{ podman system migrate; {stop_engine}; }}", quote(&format!("mountpoint -q {MACHINE_ROOT} && [ -e {marker} ]"))))
}

/// User script, run where containers get their folders (Podman's namespace): prints
/// `ducky-one-folder` only when Ducky's folder is mounted and no drive is: no `/mnt/<letter>`
/// mount and nothing at all under one (not even an empty folder's name).
pub fn check_script() -> String {
    let check = format!("mountpoint -q {MACHINE_ROOT} && ! grep -qE '^[^ ]+ /mnt/[a-z] ' /proc/mounts && [ -z \"$(find /mnt/? -mindepth 1 2>/dev/null | head -n 1)\" ] && echo ducky-one-folder");
    format!("podman unshare sh -c {}", quote(&check))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::runtimes::{select_in, Selection, Target};
    use super::*;

    #[test]
    fn each_podman_row_has_an_https_url_and_a_sha256_per_arch() {
        for arch in [Arch::X64, Arch::Arm64] {
            let rows: Vec<_> = MANIFESTS.iter().filter(|row| row.arch == arch && row.os == Os::Windows).collect();
            assert_eq!(rows.len(), 1, "{arch:?}");
            let row = rows[0];
            assert!(row.url.starts_with("https://") && row.url.ends_with(".zip"), "{}", row.url);
            assert!(row.sha256.len() == 64 && row.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!((row.name, row.version, row.folder), ("podman", PODMAN_VERSION, "podman-6.2.1"));
        }
        assert_ne!(MANIFESTS[0].sha256, MANIFESTS[1].sha256);
    }

    #[test]
    fn the_row_for_this_arch_is_picked() {
        let dir = std::env::temp_dir().join(format!("ducky-wsl-{}", crate::api::uuid4()));
        for (arch, zip) in [(Arch::X64, "windows_amd64.zip"), (Arch::Arm64, "windows_arm64.zip")] {
            match select_in(&MANIFESTS, "podman", Some(Target { os: Os::Windows, arch }), &dir).unwrap() {
                Selection::Setup(row) => assert!(row.arch == arch && row.url.ends_with(zip), "{}", row.url),
                other => panic!("{other:?}"),
            }
        }
        if let Some(here) = Target::current().filter(|t| t.os == Os::Windows) {
            assert!(matches!(select_in(&MANIFESTS, "podman", Some(here), &dir).unwrap(), Selection::Setup(row) if row.arch == here.arch));
        }
        assert!(select_in(&MANIFESTS, "podman", Some(Target { os: Os::Linux, arch: Arch::X64 }), &dir).is_err());
    }

    #[test]
    fn without_wsl_the_gate_names_wsl_and_its_fix() {
        let reason = gate(WslState::NotInstalled).unwrap_err();
        assert!(reason.split(|c: char| !c.is_alphanumeric()).any(|word| word == "WSL"));
        assert!(reason.contains("Turn on WSL"));
        assert_eq!(gate(WslState::Old).unwrap_err(), "Update WSL: run wsl --update.");
        assert!(gate(WslState::Ready).is_ok());
        // Windows' own reason first, the general sentence only when it has none.
        let said = gate_with(WslState::NoVirtualization, || Some(("the feature is missing".into(), "Turn it on.".into()))).unwrap_err();
        assert_eq!(said, "No virtual machine runs on this PC: the feature is missing. Turn it on.");
        assert!(gate_with(WslState::NoVirtualization, || None).unwrap_err().contains("BIOS"));
        assert!(gate_with(WslState::Old, || panic!("asked for no virtualization only")).is_err());
    }

    #[test]
    fn wsl_states_are_read_from_sample_outputs() {
        let ready = "Default Version: 2\n\nWSL version: 2.5.7.0\nKernel version: 6.6.87.1-1\n";
        let missing = "The Windows Subsystem for Linux is not installed. You can install by running 'wsl.exe --install'.\n";
        let no_vm = "Please enable the Virtual Machine Platform Windows feature and ensure virtualization is enabled in the BIOS.\nError code: Wsl/Service/CreateInstance/CreateVm/HCS/HCS_E_HYPERV_NOT_INSTALLED\n";
        let inbox = "Invalid command line option: --status\nUsage: wsl.exe [Argument] [Options...] [CommandLine]\n";
        assert_eq!(state_from(ready, Some(0)), Some(WslState::Ready));
        assert_eq!(state_from(missing, Some(1)), Some(WslState::NotInstalled));
        assert_eq!(state_from("", None), None);
        assert_eq!(state_from(no_vm, Some(-1)), Some(WslState::NoVirtualization));
        assert_eq!(state_from(inbox, Some(-1)), Some(WslState::Old));
        assert_eq!(state_from("Default Version: 1\n", Some(0)), Some(WslState::Old));
        let utf16: Vec<u8> = ready.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode(&utf16), ready);
        assert_eq!(decode(ready.as_bytes()), ready);
    }

    pub(crate) const NO_WSL: [&str; 3] = [
        "The Windows Subsystem for Linux is not installed. You can install by running 'wsl.exe --install'.\nFor more information please visit https://aka.ms/wslinstall\n",
        "Das Windows-Subsystem für Linux ist nicht installiert. Sie können es installieren, indem Sie \"wsl.exe --install\" ausführen.\n",
        "Weitere Informationen finden Sie unter https://aka.ms/wslinstall\n",
    ];

    #[test]
    fn only_a_clear_word_says_that_wsl_is_not_installed() {
        for said in NO_WSL {
            assert_eq!(refusal(said), Some(Refusal::NotInstalled), "{said}");
        }
        assert_eq!(refusal("Error code: Wsl/WSL_E_WSL_OPTIONAL_COMPONENT_REQUIRED"), Some(Refusal::NotInstalled));
        for error in [
            "Not enough memory resources are available.\nError code: Wsl/Service/0x8007000e",
            "Fehlercode: Wsl/0x80040154",
            "Klasse nicht registriert (0x80040154)",
            // WSL without a distro, as in the middle of a move.
            "There is no distribution. Use 'wsl.exe --install <Distro>'.\nError code: Wsl/WSL_E_DEFAULT_DISTRO_NOT_FOUND",
        ] {
            assert_eq!(refusal(error), Some(Refusal::Error), "{error}");
        }
        for unclear in ["", "\r\n", "The service is stopping.", "Use 'wsl.exe --install <Distro>' to install.", "See https://learn.microsoft.com/windows/wsl/about"] {
            assert_eq!(refusal(unclear), None, "{unclear}");
        }
    }

    #[tokio::test]
    async fn an_unclear_answer_is_asked_again_before_wsl_counts_as_missing() {
        use std::cell::Cell;
        // What each ask hears (the last one again and again): the state and how often it asked.
        async fn heard(answers: &[Option<(&str, i32)>]) -> (WslState, usize) {
            let asked = Cell::new(0);
            let ask = || {
                let at = asked.replace(asked.get() + 1).min(answers.len() - 1);
                async move { answers[at].map(|(said, code)| (said.to_string(), Some(code))) }
            };
            (state_asked(ask, true, Duration::ZERO).await, asked.get())
        }
        let odd = Some(("The service is stopping.", 1));
        let fine = Some(("Default Version: 2\n", 0));
        assert_eq!(heard(&[fine]).await, (WslState::Ready, 1));
        assert_eq!(heard(&[odd, fine]).await, (WslState::Ready, 2));
        assert_eq!(heard(&[odd, odd, fine]).await, (WslState::Ready, 3));
        assert_eq!(heard(&[odd]).await, (WslState::NotInstalled, 3));
        assert_eq!(heard(&[Some(("", 1))]).await, (WslState::NoAnswer, 3));
        assert_eq!(heard(&[odd, Some(("", 1)), odd]).await, (WslState::NoAnswer, 3));
        assert_eq!(heard(&[odd, Some(("Error code: Wsl/Service/0x8007000e", 1))]).await, (WslState::NoAnswer, 2));
        assert_eq!(heard(&[Some((NO_WSL[1], 1))]).await, (WslState::NotInstalled, 1));
        // Too late: nothing is known. No wsl.exe: it is missing.
        assert_eq!(heard(&[None]).await, (WslState::NoAnswer, 1));
        assert_eq!(state_asked(|| async { None }, false, Duration::ZERO).await, WslState::NotInstalled);
        assert!(gate(WslState::NoAnswer).unwrap_err().contains("not answering"), "nothing starts on it");
    }

    #[test]
    fn the_log_has_wsls_words_without_a_path_or_a_distros_name() {
        assert_eq!(for_the_log("The service is stopping.\r\n\r\nError code: Wsl/Service/0x8007000e\r\n"), "The service is stopping. | Error code: Wsl/Service/0x8007000e");
        assert_eq!(for_the_log("Invalid command line option: --status"), "Invalid command line option: --status");
        for (said, gone) in [
            (r"Cannot open C:\Users\Ada Lovelace\x.vhdx", "Ada"),
            (r"Cannot open \\server\Ada Lovelace\x", "Ada"),
            ("Cannot open /home/ada", "ada"),
            ("Default Distribution: Ada", "Ada"),
            ("The distro 'Ada' is busy", "Ada"),
            ("Die Distribution „Ada“ ist belegt", "Ada"),
            ("Standardverteilung： Ada", "Ada"),
        ] {
            let kept = for_the_log(said);
            assert!(!kept.contains(gone) && kept.contains("(left out)"), "{kept}");
        }
        assert_eq!(for_the_log(&"x".repeat(5000)).len(), 400);
    }

    #[test]
    fn the_install_is_one_elevated_call_without_a_distribution() {
        let (verb, program, params) = install_call();
        assert_eq!(verb, "runas");
        assert!(program.ends_with("wsl.exe"));
        assert_eq!(params, "--install --no-distribution");
        assert_eq!(install_answer(Ok(0)), serde_json::json!({"ok": true, "restart_needed": true}));
    }

    fn click() -> LocalClick {
        LocalClick::from_panel(true).unwrap()
    }

    #[test]
    fn the_update_is_one_call() {
        assert_eq!(LocalClick::from_panel(false).err().as_deref(), Some(NOT_LOCAL), "an agent's call is refused");
        let (program, args) = update_argv(true, Some((2, 5, 7)), &click()).unwrap();
        assert!(program.ends_with("wsl.exe"));
        assert_eq!(args, ["--update"]);
        assert_eq!(update_answer(Ok(0)), serde_json::json!({"ok": true, "restart_needed": true, "vm_kept": false}));
        assert_eq!(parse_version("WSL version: 2.5.7.0\nKernel version: 6.6.87.1-1\n"), Some((2, 5, 7)));
        assert_eq!(parse_version("Invalid command line option: --version"), None);
    }

    #[test]
    fn a_denied_update_keeps_the_vm_and_says_so() {
        let answer = update_answer(Err(1223));
        assert_eq!((answer["ok"].clone(), answer["vm_kept"].clone(), answer["declined"].clone()), (serde_json::json!(false), serde_json::json!(true), serde_json::json!(true)));
        let error = answer["error"].as_str().unwrap();
        assert!(error.starts_with(DECLINED) && error.contains("keeps running"));
        assert_eq!(update_answer(Ok(1))["vm_kept"], true);
    }

    #[test]
    fn missing_settings_are_explained() {
        let dir = std::env::temp_dir().join(format!("ducky-wslsettings-{}", crate::api::uuid4()));
        assert!(settings_exe(true, Some((2, 1, 5)), &dir, &click()).unwrap_err().contains("2.3 or newer"));
        assert!(settings_exe(true, None, &dir, &click()).unwrap_err().contains("Update WSL"));
        assert!(settings_exe(true, Some((2, 5, 7)), &dir, &click()).unwrap_err().contains("isn't on this PC"));
        let exe = dir.join("WSL").join("wslsettings").join("wslsettings.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "").unwrap();
        assert_eq!(settings_exe(true, Some((2, 5, 7)), &dir, &click()).unwrap(), exe);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_capacity_is_corrected_from_wslconfig() {
        let none = effective_ceiling(32 * 1024, 16, None);
        assert_eq!(none, Ceiling { memory_mb: 16 * 1024, cpus: 16, from_wslconfig: false }, "WSL's defaults, not podman's --cpus 2 --memory 2048");
        let set = effective_ceiling(32 * 1024, 16, Some("[wsl2]\nmemory=6GB # mine\nprocessors=4\n[experimental]\nmemory=1GB\n"));
        assert_eq!(set, Ceiling { memory_mb: 6 * 1024, cpus: 4, from_wslconfig: true });
        let too_big = effective_ceiling(8 * 1024, 4, Some("[wsl2]\nmemory=64GB\nprocessors=99\n"));
        assert_eq!((too_big.memory_mb, too_big.cpus), (8 * 1024, 4));
        assert_eq!(effective_ceiling(8 * 1024, 4, Some("[wsl2]\nmemory=512MB\n")).memory_mb, 512);
        assert!(!effective_ceiling(8 * 1024, 4, Some("[wsl2]\nmemory=lots\n")).from_wslconfig);
    }

    #[test]
    fn an_unsupported_host_is_refused() {
        assert_eq!(update_argv(false, None, &click()).unwrap_err(), NOT_WINDOWS);
        assert_eq!(settings_exe(false, Some((2, 5, 7)), std::path::Path::new("C:/x"), &click()).unwrap_err(), NOT_WINDOWS);
        let caps = capabilities(false, None);
        assert_eq!(caps["settings_app"], NOT_WINDOWS);
        let caps = capabilities(true, Some((2, 5, 7)));
        assert!(caps["settings_app"].is_null());
        assert!(caps["rootful_machine"].as_str().unwrap().contains("2.7.5"));
        assert!(capabilities(true, Some((2, 7, 5)))["rootful_machine"].is_null());
    }

    #[test]
    fn a_declined_prompt_is_not_an_error() {
        let answer = install_answer(Err(1223));
        assert_eq!(answer["declined"], true);
        assert_eq!(answer["error"], DECLINED);
        assert_eq!(answer["restart_needed"], false);
        assert!(install_answer(Err(5))["declined"].is_null());
    }

    #[test]
    fn only_the_sandboxes_folder_is_mounted() {
        let root = Path::new(r"C:\Users\A B\AppData\Local\UEFN-Ducky\sandboxes");
        let script = mount_script(root).unwrap();
        assert!(script.contains(r"mount -t drvfs -o rw,noatime,uid=1000,gid=1000 'C:\Users\A B\AppData\Local\UEFN-Ducky\sandboxes' /ducky/data;"), "{script}");
        // The only place the PC's path is written is the drvfs source: no folder is named after it.
        assert!(!script.contains("/mnt/c/Users") && !script.contains("mkdir -p /mnt"), "{script}");
        assert!(script.contains("mountpoint -q /ducky/data ||"), "mounted once per start");
        // Another folder already there (another data root's): let go, this one mounted instead.
        let marker = mount_marker(root).unwrap();
        let name = marker.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(marker.parent(), Some(root));
        assert!(name.starts_with(".ducky-mount-") && name.len() == ".ducky-mount-".len() + 8, "{name}");
        let unmount = script.find(&format!("if mountpoint -q /ducky/data && [ ! -e '/ducky/data/{name}' ]; then umount -l /ducky/data; fi;")).expect("remounts another folder");
        assert!(unmount < script.find("mount -t drvfs").unwrap(), "{script}");
        // One marker per folder; the same folder in another case or slash is the same one.
        let other = mount_marker(Path::new(r"C:\Users\A B\AppData\Local\UEFN-Ducky\sandboxes-2")).unwrap();
        assert_ne!(other.file_name(), marker.file_name());
        assert_eq!(mount_marker(Path::new("c:/users/a b/appdata/local/uefn-ducky/sandboxes")).unwrap().file_name(), marker.file_name());
        assert!(script.contains("-xdev -depth -type d -empty -delete"), "only empty folders, never across a mount");
        assert!(ONE_FOLDER_SCRIPT.contains("enabled=false") && ONE_FOLDER_SCRIPT.contains("mountFsTab=true") && ONE_FOLDER_SCRIPT.contains("/etc/wsl.conf.ducky-orig"));
        assert!(ONE_FOLDER_SCRIPT.ends_with("> /etc/fstab || true") && !ONE_FOLDER_SCRIPT.contains(">> /etc/fstab"), "no mount from fstab: a failed one stops the boot");
        let check = check_script();
        assert!(check.starts_with("podman unshare sh -c 'mountpoint -q /ducky/data && ") && check.contains("/mnt/[a-z] ") && check.contains("find /mnt/? -mindepth 1"));
        assert!(script.starts_with("set -e; mount --make-rshared /; "));
        let share = share_mount_script(root, "stop-the-engine").unwrap();
        assert_eq!(share, format!("podman unshare sh -c 'mountpoint -q /ducky/data && [ -e '\\''/ducky/data/{name}'\\'' ]' 2>/dev/null || {{ podman system migrate; stop-the-engine; }}"));
        for bad in [r"\\server\share", r"C:", r"relative\path", r"C:\a\..\b"] {
            assert!(mount_script(Path::new(bad)).is_none() && mount_marker(Path::new(bad)).is_none() && share_mount_script(Path::new(bad), "x").is_none(), "{bad}");
        }
    }
}
