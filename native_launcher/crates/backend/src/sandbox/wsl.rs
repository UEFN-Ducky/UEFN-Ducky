//! WSL pieces of Ducky's Podman machine on Windows (S6.2): the pinned Podman builds, the
//! WSL 2 check (S8.5's reason when it is missing) and the one-folder drvfs mount that
//! replaces the machine's automount of every drive (S1.3 step 6).

use std::path::Path;
use std::time::Duration;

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
}

impl WslState {
    /// S8.5's reasons, word for word. The badge matches the whole word `WSL`.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            WslState::Ready => None,
            WslState::NotInstalled => Some("This PC needs WSL for sandboxes. Press Turn on WSL (it asks for admin, then a restart)."),
            WslState::NoVirtualization => Some("Turn on virtualization in the PC's BIOS, or move to Windows 11."),
            WslState::Old => Some("Update WSL: run wsl --update."),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WslState::Ready => "ready",
            WslState::NotInstalled => "not_installed",
            WslState::NoVirtualization => "no_virtualization",
            WslState::Old => "old",
        }
    }
}

/// Read `wsl --status` + `wsl --version` output (joined) and `--status`'s exit code (None when
/// wsl.exe did not run at all).
pub fn state_from(output: &str, exit_code: Option<i32>) -> WslState {
    let text = output.to_lowercase();
    if ["virtual machine platform", "virtualization", "hcs_e_hyperv_not_installed", "0x80370102"].iter().any(|said| text.contains(said)) {
        return WslState::NoVirtualization;
    }
    if exit_code.is_some() && (text.contains("invalid command line option") || text.contains("default version: 1")) {
        return WslState::Old;
    }
    if exit_code == Some(0) {
        WslState::Ready
    } else {
        WslState::NotInstalled
    }
}

/// wsl.exe speaks UTF-16LE unless `WSL_UTF8=1` took; read either.
fn decode(bytes: &[u8]) -> String {
    let odd_nuls = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
    if bytes.len() >= 2 && odd_nuls * 2 >= bytes.len() / 2 {
        let units: Vec<u16> = bytes.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn wsl_exe() -> std::path::PathBuf {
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
pub async fn state() -> WslState {
    if !cfg!(windows) {
        return WslState::NotInstalled;
    }
    let Some((status, code)) = wsl_says(&["--status"]).await else {
        return WslState::NotInstalled;
    };
    let version = match code {
        Some(0) => wsl_says(&["--version"]).await.map(|(said, _)| said).unwrap_or_default(),
        _ => String::new(),
    };
    state_from(&format!("{status}\n{version}"), code)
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

fn distro_names(said: &str) -> Vec<String> {
    said.lines().map(|line| line.trim().trim_matches('\u{feff}')).filter(|line| !line.is_empty()).map(String::from).collect()
}

/// Refuse before any download or `machine init` unless WSL is ready.
pub fn gate(state: WslState) -> Result<(), String> {
    match state.reason() {
        None => Ok(()),
        Some(reason) => Err(reason.into()),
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
    let outcome = tokio::task::spawn_blocking(run_elevated).await.unwrap_or(Err(0));
    install_answer(outcome)
}

#[cfg(windows)]
fn run_elevated() -> Result<u32, u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let wide = |text: &std::ffi::OsStr| -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        text.encode_wide().chain(Some(0)).collect()
    };
    let (verb, program, params) = install_call();
    let (verb, program, params) = (wide(verb.as_ref()), wide(program.as_os_str()), wide(params.as_ref()));
    // SAFETY: plain Win32 calls; the strings outlive them and the handle is closed once.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = program.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = 0; // SW_HIDE
        if ShellExecuteExW(&mut info) == 0 {
            return Err(GetLastError());
        }
        if info.hProcess.is_null() {
            return Ok(0);
        }
        WaitForSingleObject(info.hProcess, 30 * 60 * 1000);
        let mut code = 0u32;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        Ok(code)
    }
}

#[cfg(not(windows))]
fn run_elevated() -> Result<u32, u32> {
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

/// Where WSL (and so Podman's `-v` translation) sees `windows`: `/mnt/<drive>/...`.
pub fn mount_point(windows: &Path) -> Option<String> {
    drive_path(windows).map(|(drive, rest)| format!("/mnt/{drive}{rest}"))
}

fn fstab_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace(' ', "\\040").replace('\t', "\\011")
}

/// The one drvfs line that mounts `windows` (and nothing else of the PC) as the machine's user.
pub fn fstab_line(windows: &Path) -> Option<String> {
    let (drive, rest) = drive_path(windows)?;
    let source = format!("{}:{}", drive.to_ascii_uppercase(), rest.replace('/', "\\"));
    Some(format!("{} {} drvfs rw,noatime,uid=1000,gid=1000 0 0", fstab_escape(&source), fstab_escape(&mount_point(windows)?)))
}

/// One POSIX shell word.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Root shell script: keep the originals once, turn automount off (every other section of
/// `/etc/wsl.conf` stays), mount only `windows` through `/etc/fstab`. Takes effect on restart.
pub fn one_folder_script(windows: &Path) -> Option<String> {
    let line = fstab_line(windows)?;
    let point = mount_point(windows)?;
    Some(format!(
        "set -e; cp -n /etc/wsl.conf /etc/wsl.conf.ducky-orig; touch /etc/fstab; cp -n /etc/fstab /etc/fstab.ducky-orig; \
         awk '/^\\[/{{skip=($0==\"[automount]\")}} !skip' /etc/wsl.conf.ducky-orig > /etc/wsl.conf; \
         printf '\\n[automount]\\nenabled=false\\nmountFsTab=true\\n' >> /etc/wsl.conf; \
         grep -v ' drvfs ' /etc/fstab.ducky-orig > /etc/fstab || true; printf '%s\\n' {} >> /etc/fstab; mkdir -p {}",
        quote(&line),
        quote(&point)
    ))
}

/// Root shell script that puts automount back as it was (the fallback).
pub const RESTORE_SCRIPT: &str =
    "set -e; if [ -f /etc/wsl.conf.ducky-orig ]; then cp /etc/wsl.conf.ducky-orig /etc/wsl.conf; fi; if [ -f /etc/fstab.ducky-orig ]; then cp /etc/fstab.ducky-orig /etc/fstab; fi";

/// Prints `ducky-one-folder` only when `windows` is mounted and the drive itself is not.
pub fn check_script(windows: &Path) -> Option<String> {
    let (drive, _) = drive_path(windows)?;
    Some(format!("mountpoint -q {} && ! mountpoint -q /mnt/{drive} && echo ducky-one-folder", quote(&mount_point(windows)?)))
}

#[cfg(test)]
mod tests {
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
    }

    #[test]
    fn wsl_states_are_read_from_sample_outputs() {
        let ready = "Default Version: 2\n\nWSL version: 2.5.7.0\nKernel version: 6.6.87.1-1\n";
        let missing = "The Windows Subsystem for Linux is not installed. You can install by running 'wsl.exe --install'.\n";
        let no_vm = "Please enable the Virtual Machine Platform Windows feature and ensure virtualization is enabled in the BIOS.\nError code: Wsl/Service/CreateInstance/CreateVm/HCS/HCS_E_HYPERV_NOT_INSTALLED\n";
        let inbox = "Invalid command line option: --status\nUsage: wsl.exe [Argument] [Options...] [CommandLine]\n";
        assert_eq!(state_from(ready, Some(0)), WslState::Ready);
        assert_eq!(state_from(missing, Some(1)), WslState::NotInstalled);
        assert_eq!(state_from("", None), WslState::NotInstalled);
        assert_eq!(state_from(no_vm, Some(-1)), WslState::NoVirtualization);
        assert_eq!(state_from(inbox, Some(-1)), WslState::Old);
        assert_eq!(state_from("Default Version: 1\n", Some(0)), WslState::Old);
        let utf16: Vec<u8> = ready.encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode(&utf16), ready);
        assert_eq!(decode(ready.as_bytes()), ready);
    }

    #[test]
    fn the_install_is_one_elevated_call_without_a_distribution() {
        let (verb, program, params) = install_call();
        assert_eq!(verb, "runas");
        assert!(program.ends_with("wsl.exe"));
        assert_eq!(params, "--install --no-distribution");
        assert_eq!(install_answer(Ok(0)), serde_json::json!({"ok": true, "restart_needed": true}));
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
        assert_eq!(mount_point(root).unwrap(), "/mnt/c/Users/A B/AppData/Local/UEFN-Ducky/sandboxes");
        assert_eq!(
            fstab_line(root).unwrap(),
            r"C:\\Users\\A\040B\\AppData\\Local\\UEFN-Ducky\\sandboxes /mnt/c/Users/A\040B/AppData/Local/UEFN-Ducky/sandboxes drvfs rw,noatime,uid=1000,gid=1000 0 0"
        );
        let script = one_folder_script(root).unwrap();
        assert!(script.contains("enabled=false") && script.contains("mountFsTab=true") && script.contains("/etc/wsl.conf.ducky-orig"));
        assert!(check_script(root).unwrap().contains("! mountpoint -q /mnt/c &&"));
        for bad in [r"\\server\share", r"C:", r"relative\path", r"C:\a\..\b"] {
            assert!(fstab_line(Path::new(bad)).is_none(), "{bad}");
        }
    }
}
