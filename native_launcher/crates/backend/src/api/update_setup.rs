//! The in-app update through the Setup installer (`apply_update`, `get_update_progress`,
//! `cancel_update`, `installer_url_allowed`, the installer cache, the resumed download,
//! the sha256 check, `_launch_setup_until_handoff`). Installed Windows copies; Linux and
//! macOS go to [`super::unix`].
//!
//! Setup is downloaded (or a verified earlier download reused), checked against the feed's
//! sha256, started silently, and this backend closes once the install is under way. A
//! declined UAC prompt leaves the app running with the cached installer.
//!
//! ponytail: the IDE bridges are not stopped first: Setup's /FORCECLOSEAPPLICATIONS closes them.
#![allow(clippy::disallowed_methods)] // the disk and process work runs in `spawn_blocking`

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::api::app_info::notes::{newer, parse_version};
use super::fetch::{after_try, download_resumable, host_order, Fail, Plan};
use crate::agent::turn::state::RUNS;
use crate::api::site::app_version;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

/// Inno silent upgrade: no wizard, close anything still holding the install folder, never
/// restart Windows. Relaunch is Setup's own (LaunchApp at ssDone), never from here.
const SILENT_INSTALL_ARGS: [&str; 5] = ["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/CLOSEAPPLICATIONS", "/FORCECLOSEAPPLICATIONS"];
pub const INSTALL_DECLINED: &str = "Installer did not finish. If Windows asked for permission, choose Yes and try again — the download is already cached.";
pub const CANCELLED: &str = "Update cancelled.";
const SETUP_LOGS_KEPT: usize = 5;

struct Progress {
    stage: &'static str,
    done: u64,
    total: u64,
    error: Option<String>,
}

static PROGRESS: Mutex<Progress> = Mutex::new(Progress { stage: "idle", done: 0, total: 0, error: None });
static CANCEL: AtomicBool = AtomicBool::new(false);

fn progress() -> std::sync::MutexGuard<'static, Progress> {
    PROGRESS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn stage(name: &'static str) {
    let mut state = progress();
    state.stage = name;
    state.error = None;
}

/// `get_update_progress`.
pub fn snapshot() -> Value {
    let state = progress();
    json!({"stage": state.stage, "downloaded_bytes": state.done, "total_bytes": state.total, "error": state.error})
}

/// `cancel_update`: stop a download or check in flight.
pub fn cancel() -> Value {
    CANCEL.store(true, Ordering::SeqCst);
    json!({"ok": true})
}

fn cancelled() -> bool {
    CANCEL.load(Ordering::SeqCst)
}

pub(super) fn result(ok: bool, error: Option<String>, name: &'static str) -> Value {
    {
        let mut state = progress();
        state.stage = name;
        state.error = error.clone();
    }
    json!({"ok": ok, "error": error, "stage": name})
}

/// `installer_url_allowed`: HTTPS anywhere; plain http only on this PC (a local rehearsal).
pub fn installer_url_allowed(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url.trim()) else { return false };
    match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(|host| ["127.0.0.1", "localhost", "[::1]", "::1"].contains(&host.to_lowercase().as_str())),
        _ => false,
    }
}

/// `_installer_download_path`: never named UEFN-Ducky* (a shutdown sweep ends those).
pub fn installer_path(cache: &Path, version: &str) -> PathBuf {
    let safe: String = version.chars().filter(|c| c.is_ascii_alphanumeric() || ".-_".contains(*c)).collect();
    cache.join(format!("Setup-{}.exe", if safe.is_empty() { "latest" } else { &safe }))
}

pub(super) fn sha256_of(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let (mut file, mut digest, mut buf) = (std::fs::File::open(path)?, Sha256::new(), vec![0u8; 1024 * 1024]);
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(format!("{:x}", digest.finalize())),
            read => digest.update(&buf[..read]),
        }
    }
}

pub(super) fn mismatch(expected: &str, actual: &str) -> Option<String> {
    (actual != expected.trim().to_lowercase()).then(|| format!("SHA256 mismatch: expected {expected}, got {actual}"))
}

/// `_cached_installer_usable`: an earlier download, whole and matching the feed's digest.
fn cached_usable(dest: &Path, sha256: &str) -> bool {
    dest.metadata().is_ok_and(|meta| meta.is_file() && meta.len() > 0) && sha256_of(dest).is_ok_and(|actual| mismatch(sha256, &actual).is_none())
}

/// `sweep_installer_cache`'s file part: drop cached Setups not newer than `floor`.
pub fn sweep_cache(cache: &Path, floor: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(cache) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(version) = name.strip_prefix("Setup-").and_then(|rest| rest.strip_suffix(".exe")) else { continue };
        if parse_version(version).is_some() && newer(floor, version) {
            continue; // an update for a version not here yet: kept
        }
        removed += usize::from(std::fs::remove_file(entry.path()).is_ok());
    }
    removed
}

/// `setup_log_args`: every Setup run leaves a log; the newest few are kept.
fn log_args(logs: &Path) -> Vec<String> {
    let _ = std::fs::create_dir_all(logs);
    let mut old: Vec<(std::time::SystemTime, PathBuf)> = std::fs::read_dir(logs)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("setup-") && entry.file_name().to_string_lossy().ends_with(".log"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    old.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in old.iter().skip(SETUP_LOGS_KEPT - 1) {
        let _ = std::fs::remove_file(path);
    }
    // ponytail: the UTC time of day (Python names it by the local clock); only its order matters.
    let at = crate::store::now();
    let second = (at as i64).rem_euclid(86_400);
    let stamp = format!("setup-{}-{:02}{:02}{:02}.log", super::network::utc_day(at).replace('-', ""), second / 3600, second / 60 % 60, second % 60);
    vec![format!("/LOG={}", logs.join(stamp).to_string_lossy())]
}

/// `_silent_install_args`: the install's own scope, so a per-machine install updates in
/// place instead of making a second per-user copy.
fn install_args(scope: &str, logs: &Path) -> Vec<String> {
    let mut args: Vec<String> = SILENT_INSTALL_ARGS.iter().map(|arg| arg.to_string()).collect();
    args.push(if scope == "machine" { "/ALLUSERS" } else { "/CURRENTUSER" }.into());
    args.extend(log_args(logs));
    args
}

/// Starting Setup and closing this backend: tests give their own.
pub trait Installer: Send + Sync {
    /// Start Setup and wait until it hands off: its exit code, and whether it still
    /// installs. Blocking.
    fn launch(&self, exe: &Path, args: &[String], machine: bool) -> (i32, bool);
    /// Close this backend in a moment, so the answer still reaches the window.
    fn exit_soon(&self);
    /// Check the publisher's Authenticode signature before launch. The installer record's
    /// hash comes from the same feed as its URL, so the signature is the check a feed or
    /// CDN compromise can't fake. Off only for test fakes, whose "Setup" is a few bytes.
    fn checks_signature(&self) -> bool {
        true
    }
}

pub struct Real;

#[cfg(windows)]
mod windows_setup {
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    const NO_WINDOW: u32 = 0x0800_0000;
    const NEW_GROUP: u32 = 0x0000_0200;
    const BREAKAWAY: u32 = 0x0100_0000;
    /// The Ducky Setup host runs the Inno installer as this file.
    const SETUP_ENGINE_EXE: &str = "setup-engine.exe";
    /// After the unelevated stub exits (UAC Yes: an elevated child), how long to look for it.
    const ELEVATION_HANDOFF: Duration = Duration::from_secs(2);
    /// A fresh download often loses its first start to Defender; one retry.
    const LAUNCH_RETRY: Duration = Duration::from_millis(1250);

    /// `_popen_setup`: Setup outlives this process and its job.
    fn spawn(exe: &Path, args: &[String]) -> Option<Child> {
        [NO_WINDOW | NEW_GROUP | BREAKAWAY, NO_WINDOW | BREAKAWAY, NO_WINDOW, 0].into_iter().find_map(|flags| Command::new(exe).args(args).creation_flags(flags).spawn().ok())
    }

    /// `_host_handoff_signalled`: the Setup host reports the elevated install started.
    fn handoff_signalled(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::OpenEventW;
        let name: Vec<u16> = format!("Local\\UEFN-Ducky-Setup-Handoff-{pid}").encode_utf16().chain([0]).collect();
        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the call.
        let handle = unsafe { OpenEventW(0x0010_0000, 0, name.as_ptr()) };
        if handle.is_null() {
            return false;
        }
        // SAFETY: a handle OpenEventW just gave.
        unsafe { CloseHandle(handle) };
        true
    }

    /// `_installer_process_running`: Setup or the host's Inno engine is alive.
    fn installer_running(exe: &Path) -> bool {
        let Ok(out) = Command::new("tasklist").args(["/FO", "CSV", "/NH"]).creation_flags(NO_WINDOW).output() else { return false };
        let name = exe.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        String::from_utf8_lossy(&out.stdout).lines().filter_map(|row| row.split(',').next()).map(|image| image.trim().trim_matches('"').to_lowercase()).any(|image| image == name || image == SETUP_ENGINE_EXE)
    }

    fn still_running_after_wait(exe: &Path) -> bool {
        let deadline = Instant::now() + ELEVATION_HANDOFF;
        while Instant::now() < deadline {
            if installer_running(exe) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        installer_running(exe)
    }

    /// `_wait_setup_exit`: the exit code, or None once the host reports the UAC hand-off.
    fn wait_exit(child: &mut Child) -> Option<i32> {
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return Some(status.code().unwrap_or(1)),
                Ok(None) if handoff_signalled(child.id()) => return None,
                Ok(None) => std::thread::sleep(Duration::from_millis(200)),
                Err(_) => return Some(1),
            }
        }
    }

    /// `_launch_setup_until_handoff`: a per-user install is not waited for (closing
    /// applications would end this backend, and Setup with it); a per-machine one waits
    /// for the unelevated stub to hand off.
    pub fn launch(exe: &Path, args: &[String], machine: bool) -> (i32, bool) {
        let mut last = 1;
        for attempt in 0..2 {
            if attempt > 0 {
                std::thread::sleep(LAUNCH_RETRY);
            }
            let Some(mut child) = spawn(exe, args) else { continue };
            if !machine {
                std::thread::sleep(Duration::from_millis(250));
                match child.try_wait() {
                    Ok(None) => return (0, true),
                    _ if installer_running(exe) => return (0, true),
                    Ok(Some(status)) => last = status.code().unwrap_or(1),
                    Err(_) => last = 1,
                }
                continue;
            }
            let Some(code) = wait_exit(&mut child) else { return (0, true) };
            last = code;
            if still_running_after_wait(exe) {
                return (code, true);
            }
            if code == 0 {
                return (0, false);
            }
        }
        (last, false)
    }
}

impl Installer for Real {
    fn launch(&self, exe: &Path, args: &[String], machine: bool) -> (i32, bool) {
        #[cfg(windows)]
        return windows_setup::launch(exe, args, machine);
        #[cfg(not(windows))]
        {
            let _ = (exe, args, machine);
            (1, false)
        }
    }

    fn exit_soon(&self) {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(150));
            super::switch::Seam::exit(&super::switch::Real);
        });
    }
}

/// Where Setup goes, where its logs go, and the download page an error points at.
pub struct Places {
    pub cache: PathBuf,
    pub logs: PathBuf,
    pub download_page: String,
}

/// `_download_error`: a Setup download that gave up, in words a person can act on.
fn download_error(fail: &Fail, page: &str) -> String {
    let browser = format!("You can also get the installer in your browser: {page}");
    match fail {
        Fail::Http(code) => format!("The download server answered with an error (HTTP {code}). Try again in a minute. {browser}"),
        other => format!("{} {browser}", super::switch::failure_message(other)),
    }
}

/// `_download`: the installer, resumed after drops, on either storage host.
pub(super) async fn download(api: Option<&Api>, url: &str, page: &str) -> Result<Vec<u8>, String> {
    let on_chunk = |done: u64, total: u64| {
        let mut state = progress();
        (state.done, state.total) = (done, total);
    };
    let stop = cancelled;
    let plan = Plan { delay: super::fetch::retry_delay, wait: Duration::from_secs(120), content_checked: true, on_chunk: Some(&on_chunk), cancelled: Some(&stop) };
    let (order, mut buf) = (host_order(url, crate::store::now()), Vec::new());
    for at in 0..order.len() {
        let tried = download_resumable(&order[at], &mut buf, &plan).await;
        if cancelled() {
            return Err(CANCELLED.into());
        }
        match after_try(api, url, &order, at, tried).await {
            Ok(Some(())) => return Ok(buf),
            Ok(None) => continue,
            Err(fail) => return Err(download_error(&fail, page)),
        }
    }
    Err("Update download failed.".into())
}

/// Agent runs stop before an update replaces this program.
pub(super) fn stop_agents() {
    stage("stopping_agents");
    for conv_id in RUNS.running() {
        RUNS.cancel(&conv_id, false);
    }
}

/// `apply_update` for the given update `status` (`get_app_update_status`'s answer).
pub async fn apply(api: Option<&Api>, installer: Arc<dyn Installer>, status: &Value, places: &Places) -> Value {
    CANCEL.store(false, Ordering::SeqCst);
    {
        let mut state = progress();
        *state = Progress { stage: "check", done: 0, total: 0, error: None };
    }
    let text = |key: &str| status.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    if !cfg!(windows) && !cfg!(test) {
        return super::unix::apply(api, status, &places.download_page, installer, cfg!(target_os = "macos")).await;
    }
    let channel = text("channel");
    if channel == "dev" {
        return result(false, Some("Dev builds cannot self-update — only production installs update from the Store.".into()), "check");
    }
    if status["installed"] != true || channel != "installed" {
        return result(false, Some("Only an installed production copy can update from the Store.".into()), "check");
    }
    if status["update_available"] != true {
        return result(false, Some("No update available.".into()), "check");
    }
    let url = text("installer_url");
    if url.is_empty() {
        return result(false, Some("Update feed has no installerUrl.".into()), "check");
    }
    if !installer_url_allowed(&url) {
        return result(false, Some(format!("Refusing non-HTTPS installer URL: {url}")), "check");
    }
    let sha256 = text("installer_sha256");
    if sha256.is_empty() {
        return result(false, Some("Update feed is missing installerSha256 — refusing to install.".into()), "check");
    }

    stop_agents();
    if cancelled() {
        return result(false, Some(CANCELLED.into()), "stopping_agents");
    }

    let remote = text("remote_version");
    let dest = installer_path(&places.cache, &remote);
    let cached = {
        let (dest, sha256) = (dest.clone(), sha256.clone());
        tokio::task::spawn_blocking(move || cached_usable(&dest, &sha256).then(|| dest.metadata().map_or(0, |meta| meta.len()))).await.ok().flatten()
    };
    if let Some(size) = cached {
        // A verified earlier download (a declined UAC prompt): used again.
        let mut state = progress();
        (state.stage, state.done, state.total, state.error) = ("verify", size, size, None);
    } else {
        let gone = dest.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(gone)).await;
        stage("download");
        let body = match download(api, &url, &places.download_page).await {
            Ok(body) => body,
            Err(error) => return result(false, Some(error), "download"),
        };
        stage("verify");
        if cancelled() {
            return result(false, Some(CANCELLED.into()), "verify");
        }
        if let Some(error) = mismatch(&sha256, &format!("{:x}", Sha256::digest(&body))) {
            return result(false, Some(error), "verify");
        }
        let target = dest.clone();
        let saved = tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(target.parent().unwrap_or(Path::new(".")))?;
            let part = target.with_extension("exe.part");
            std::fs::write(&part, &body)?;
            std::fs::OpenOptions::new().read(true).write(true).open(&part)?.sync_all()?;
            std::fs::rename(&part, &target)
        })
        .await;
        if let Ok(Err(error)) | Err(error) = saved.map_err(std::io::Error::other) {
            return result(false, Some(format!("The installer could not be saved ({error})")), "download");
        }
    }
    if cancelled() {
        return result(false, Some(CANCELLED.into()), "verify");
    }
    if installer.checks_signature() && !super::update_stage::authenticode_ok(&dest).await {
        let gone = dest.clone();
        let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(gone)).await;
        let signer = super::update_stage::SIGNER;
        return result(false, Some(format!("The downloaded installer is not signed by {signer} — refusing to run it.")), "verify");
    }

    stage("launch");
    let args = install_args(&text("install_scope"), &places.logs);
    stage("installing");
    let machine = text("install_scope") == "machine";
    let (code, running) = {
        let (installer, dest) = (Arc::clone(&installer), dest.clone());
        tokio::task::spawn_blocking(move || installer.launch(&dest, &args, machine)).await.unwrap_or((1, false))
    };
    if running {
        // The install is under way: close so it can replace this program.
        installer.exit_soon();
        return result(true, None, "restarting");
    }
    if code != 0 {
        // UAC No, or the install failed: the verified download stays for the next try.
        return result(false, Some(INSTALL_DECLINED.into()), "installing");
    }
    // Setup finished and this backend still runs.
    let (cache, floor) = (places.cache.clone(), if remote.is_empty() { app_version().to_string() } else { remote.clone() });
    let _ = tokio::task::spawn_blocking(move || {
        let _ = std::fs::remove_file(&dest);
        sweep_cache(&cache, &floor)
    })
    .await;
    installer.exit_soon();
    result(true, None, "restarting")
}

/// `uninstaller_link.EXE_NAME`: UEFN Ducky's own uninstaller, in the install folder.
const UNINSTALLER_EXE: &str = "Uninstall UEFN Ducky.exe";

/// What `launch_uninstall` runs for an install (`get_install_info`): the command line, and
/// whether it is Ducky's own uninstaller (its window can still keep Ducky, so the app
/// stays open). Never the quiet command first: that is Inno's silent uninstall.
pub fn uninstall_command(info: &Value) -> Result<(String, bool), String> {
    if info["installed"] != true {
        return Err("This copy is portable — nothing to uninstall.".into());
    }
    let location = info.get("install_location").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let own = Path::new(&location).join(UNINSTALLER_EXE);
    if !location.is_empty() && own.is_file() {
        return Ok((format!("\"{}\"", own.to_string_lossy()), true));
    }
    let said = |key: &str| info.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let command = Some(said("uninstall_command")).filter(|c| !c.is_empty()).unwrap_or_else(|| said("quiet_uninstall_command"));
    if command.is_empty() {
        return Err("No uninstall command registered.".into());
    }
    Ok((command, false))
}

/// Start a full command line as Windows parses it (an UninstallString: a quoted EXE and
/// its arguments).
fn start_command_line(command: &str) -> Result<(), String> {
    let command = command.trim();
    let (program, rest) = match command.strip_prefix('"') {
        Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
        None => command.split_once(' ').unwrap_or((command, "")),
    };
    let mut started = std::process::Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if !rest.trim().is_empty() {
            started.raw_arg(rest.trim());
        }
    }
    #[cfg(not(windows))]
    started.args(rest.split_whitespace());
    started.spawn().map(drop).map_err(|error| error.to_string())
}

/// `launch_uninstall`: open UEFN Ducky's uninstaller; only the registered command (an
/// older all-users install) closes the app, as Inno's uninstaller needs it closed.
pub async fn uninstall(info: &Value, installer: &dyn Installer) -> Value {
    let (command, own_window) = match uninstall_command(info) {
        Ok(found) => found,
        Err(error) => return result(false, Some(error), "check"),
    };
    let line = command.clone();
    match tokio::task::spawn_blocking(move || start_command_line(&line)).await.unwrap_or_else(|error| Err(error.to_string())) {
        Err(error) => result(false, Some(error), "launch"),
        Ok(()) if own_window => result(true, None, "opened"),
        Ok(()) => {
            installer.exit_soon();
            result(true, None, "uninstalling")
        }
    }
}

/// The real places: %TEMP%\UEFN-Ducky and the app's logs folder.
pub async fn places(api: &Api) -> Places {
    Places { cache: std::env::temp_dir().join("UEFN-Ducky"), logs: api.repos.data_dir().join("logs"), download_page: super::download_page(api).await }
}

#[cfg(test)]
mod tests {
    use super::super::fetch::tests::{reply, serve};
    use super::*;

    #[derive(Default)]
    struct Fake {
        launched: Mutex<Vec<Vec<String>>>,
        exits: Mutex<u32>,
        answer: Mutex<(i32, bool)>,
        signature: bool,
    }

    impl Installer for Fake {
        fn launch(&self, _exe: &Path, args: &[String], _machine: bool) -> (i32, bool) {
            self.launched.lock().unwrap().push(args.to_vec());
            *self.answer.lock().unwrap()
        }

        fn exit_soon(&self) {
            *self.exits.lock().unwrap() += 1;
        }

        fn checks_signature(&self) -> bool {
            self.signature
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_unsigned_setup_is_refused_and_not_kept() {
        const BODY: &[u8] = b"not a signed Setup";
        let good = format!("{:x}", Sha256::digest(BODY));
        let (base, _seen) = serve(|_| reply("200 OK", &[("Content-Length", BODY.len().to_string())], BODY)).await;
        let places = places("unsigned");
        let fake = Arc::new(Fake { signature: true, ..Fake::default() });
        let installer: Arc<dyn Installer> = fake.clone();
        let refused = apply(None, installer, &status(&format!("{base}/s.exe"), &good), &places).await;
        assert_eq!(refused["stage"], "verify");
        assert!(refused["error"].as_str().unwrap().contains("not signed by"));
        assert!(fake.launched.lock().unwrap().is_empty());
        assert!(!installer_path(&places.cache, "9.0.0").exists(), "an unsigned download is never kept");
        let _ = std::fs::remove_dir_all(places.cache.parent().unwrap());
    }

    fn places(name: &str) -> Places {
        let root = std::env::temp_dir().join(format!("ducky-setup-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        Places { cache: root.join("cache"), logs: root.join("logs"), download_page: "https://example.test/download".into() }
    }

    fn status(url: &str, sha256: &str) -> Value {
        json!({"channel": "installed", "installed": true, "update_available": true, "installer_url": url, "installer_sha256": sha256, "remote_version": "9.0.0", "install_scope": "user"})
    }

    #[test]
    fn only_https_or_this_pc_and_the_cache_keeps_newer_setups() {
        assert!(installer_url_allowed("https://cdn.example/Setup.exe") && installer_url_allowed("http://127.0.0.1:9/s.exe") && installer_url_allowed("http://localhost/s.exe"));
        assert!(!installer_url_allowed("http://cdn.example/Setup.exe") && !installer_url_allowed("file:///C:/s.exe") && !installer_url_allowed("nonsense"));
        let places = places("sweep");
        std::fs::create_dir_all(&places.cache).unwrap();
        for version in ["1.0.0", "2.0.0", "3.0.0", "latest"] {
            std::fs::write(installer_path(&places.cache, version), b"x").unwrap();
        }
        assert_eq!(installer_path(&places.cache, "9/../x"), places.cache.join("Setup-9..x.exe"));
        assert_eq!(sweep_cache(&places.cache, "2.0.0"), 3);
        assert!(installer_path(&places.cache, "3.0.0").exists());
        let _ = std::fs::remove_dir_all(places.cache.parent().unwrap());
    }

    #[test]
    fn the_uninstaller_is_ducky_s_own_then_the_registered_command_never_the_quiet_one_first() {
        let root = places("uninstall").cache.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&root).unwrap();
        let info = |location: &str, loud: &str, quiet: &str| json!({"installed": true, "install_location": location, "uninstall_command": loud, "quiet_uninstall_command": quiet});
        assert_eq!(uninstall_command(&json!({"installed": false})).unwrap_err(), "This copy is portable — nothing to uninstall.");
        assert_eq!(uninstall_command(&info("", "", "")).unwrap_err(), "No uninstall command registered.");
        assert_eq!(uninstall_command(&info("", "", "\"q.exe\" /SILENT")).unwrap(), ("\"q.exe\" /SILENT".to_string(), false));
        let location = root.to_string_lossy().to_string();
        assert_eq!(uninstall_command(&info(&location, "\"unins000.exe\"", "q")).unwrap(), ("\"unins000.exe\"".to_string(), false));
        std::fs::write(root.join(UNINSTALLER_EXE), b"x").unwrap();
        assert_eq!(uninstall_command(&info(&location, "\"unins000.exe\"", "q")).unwrap(), (format!("\"{}\"", root.join(UNINSTALLER_EXE).to_string_lossy()), true));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn setup_is_checked_cancelled_declined_or_started() {
        const BODY: &[u8] = b"pretend Setup bytes";
        let good = format!("{:x}", Sha256::digest(BODY));
        let (base, seen) = serve(|head| {
            if head.starts_with("GET /cancel") {
                cancel();
            }
            reply("200 OK", &[("Content-Length", BODY.len().to_string())], BODY)
        })
        .await;
        let places = places("apply");
        let fake = Arc::new(Fake::default());
        let installer: Arc<dyn Installer> = fake.clone();

        let refused = apply(None, Arc::clone(&installer), &status("http://cdn.example/Setup.exe", &good), &places).await;
        assert_eq!((&refused["ok"], &refused["error"]), (&json!(false), &json!("Refusing non-HTTPS installer URL: http://cdn.example/Setup.exe")));
        assert_eq!(apply(None, Arc::clone(&installer), &status(&format!("{base}/s.exe"), ""), &places).await["error"], "Update feed is missing installerSha256 — refusing to install.");

        let wrong = apply(None, Arc::clone(&installer), &status(&format!("{base}/s.exe"), "00ff"), &places).await;
        assert_eq!((&wrong["stage"], wrong["error"].as_str().unwrap().starts_with("SHA256 mismatch: expected 00ff, got ")), (&json!("verify"), true));
        assert!(!installer_path(&places.cache, "9.0.0").exists(), "a wrong download is never kept");

        let stopped = apply(None, Arc::clone(&installer), &status(&format!("{base}/cancel.exe"), &good), &places).await;
        assert_eq!((&stopped["error"], &stopped["stage"]), (&json!(CANCELLED), &json!("download")));
        assert!(fake.launched.lock().unwrap().is_empty());

        *fake.answer.lock().unwrap() = (1, false);
        let declined = apply(None, Arc::clone(&installer), &status(&format!("{base}/s.exe"), &good), &places).await;
        assert_eq!((&declined["error"], &declined["stage"]), (&json!(INSTALL_DECLINED), &json!("installing")));
        assert!(installer_path(&places.cache, "9.0.0").exists(), "kept for the next try");
        let args = fake.launched.lock().unwrap()[0].clone();
        assert!(args.starts_with(&SILENT_INSTALL_ARGS.map(String::from)) && args.contains(&"/CURRENTUSER".to_string()) && args.last().unwrap().starts_with("/LOG="));

        let requests = seen.lock().unwrap().len();
        *fake.answer.lock().unwrap() = (0, true);
        let started = apply(None, Arc::clone(&installer), &status(&format!("{base}/s.exe"), &good), &places).await;
        assert_eq!((&started["ok"], &started["stage"]), (&json!(true), &json!("restarting")));
        assert_eq!(seen.lock().unwrap().len(), requests, "the verified cached Setup is used again");
        assert_eq!(*fake.exits.lock().unwrap(), 1);
        assert_eq!(snapshot()["stage"], "restarting");
        let _ = std::fs::remove_dir_all(places.cache.parent().unwrap());
    }
}
